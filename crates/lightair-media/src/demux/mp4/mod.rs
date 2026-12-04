//! MP4, MOV, M4A, 3GP: progressive and fragmented, from ISO/IEC 14496-12/14/15 and the QuickTime
//! File Format.
//!
//! Opening reads the top-level boxes' headers and the `moov` (wherever it is), counting and
//! timing each track's samples; the full sample index ([`index::Index`], compact) is built from
//! the tables when a track is first read or sought, so probing touches no more than the headers.
//! A fragmented file's first `moof`s are read at once and its end is estimated from `mfra` or its
//! last `moof`; the rest are read as reading reaches them, so a recording still being written
//! opens and keeps growing as it's read. Edit lists and AAC priming are applied to the
//! timestamps ([`edits`]); packets come out in file order across the selected tracks.
//!
//! Damaged files: a `mdat` cut short ends cleanly at the last whole sample, samples placed past
//! the file's end are skipped, and garbage between fragments is skipped by scanning for the next
//! `moof`; each is said once in [`Demuxer::warnings`].

mod boxes;
mod edits;
mod entry;
mod index;
mod meta;
mod trak;

use std::io::{self, Read, SeekFrom};

use bytes::Bytes;

use self::boxes::{Buf, children, find, plausible_kind};
use self::edits::EditMap;
use self::index::{Cursor, Index};
use self::trak::Trak;
use crate::demux::{Demuxer, Metadata, SeekMode, Source};
use crate::headers;
use crate::packet::{AudioInfo, Codec, Colour, Packet, Rotation, Track, TrackKind, VideoInfo};
use crate::sniff::Format;
use crate::time::{Rational, Timebase};
use crate::{Error, Result};

/// The largest `moov` read into memory.
const MAX_MOOV: u64 = 512 << 20;
/// The largest `moof`.
const MAX_MOOF: u64 = 64 << 20;
/// The largest single sample (an 8K ProRes 4444 XQ frame is under half of it).
const MAX_SAMPLE: u64 = 256 << 20;
/// PCM frames per packet (PCM is stored one frame per sample).
const PCM_PACKET_FRAMES: u32 = 4096;
/// Gaps up to this are read through rather than sought over.
const READ_THROUGH: u64 = 64 << 10;

/// The track names muxers write when a track has none of its own.
const DEFAULT_TRACK_NAMES: [&str; 16] = [
    "SoundHandler",
    "VideoHandler",
    "SubtitleHandler",
    "DataHandler",
    "TimeCodeHandler",
    "Core Media Audio",
    "Core Media Video",
    "Core Media Text",
    "Core Media Time Code",
    "Core Media Closed Caption",
    "Apple Sound Media Handler",
    "Apple Video Media Handler",
    "Apple Alias Data Handler",
    "ISO Media file produced by Google Inc.",
    "Mainconcept MP4 Sound Media Handler",
    "Mainconcept MP4 Video Media Handler",
];

/// A handler name a muxer wrote by itself (the list above, or a recorder's encoder id such as
/// `simple_aac_recording0`).
fn is_default_name(n: &str) -> bool {
    DEFAULT_TRACK_NAMES.contains(&n) || n.starts_with("simple_aac") || n.starts_with("simple_video")
}

/// `trex` defaults for a fragmented track.
#[derive(Debug, Clone, Copy, Default)]
struct Trex {
    duration: u32,
    size: u32,
    flags: u32,
}

struct TrackState {
    id: u32,
    index: Index,
    /// `index` is the full one (not only counts and times).
    full: bool,
    edits: EditMap,
    timescale: u32,
    /// First sample read (samples before it aren't needed for anything shown).
    start: u32,
    /// Sample ranges skipped between edit segments.
    skips: Vec<(u32, u32)>,
    cur: Cursor,
    selected: bool,
    /// Past the presentation's end.
    ended: bool,
    pcm_frame_bytes: Option<u32>,
    /// Audio packets to decode before the one a seek lands on.
    roll: u32,
    trex: Trex,
    /// Decode time after the last fragment's samples (for fragments without `tfdt`).
    frag_dts: i64,
    /// The file has an edit list for it.
    has_edits: bool,
    /// Decode times move back by this (negative composition offsets).
    dts_shift: i64,
    /// A fragmented track's end in media time, estimated from the last fragment before every
    /// fragment has been read.
    end_hint: Option<i64>,
}

/// An MP4 or QuickTime file's demuxer.
pub struct Mp4Demuxer {
    src: Box<dyn Source>,
    /// Where the source is positioned (`u64::MAX`: unknown).
    pos: u64,
    len: Option<u64>,
    format: Format,
    tracks: Vec<Track>,
    traks: Vec<Trak>,
    st: Vec<TrackState>,
    movie_tb: Timebase,
    movie_duration: u64,
    metadata: Metadata,
    warnings: Vec<String>,
    fragmented: bool,
    /// Where to look for the next top-level box of a fragmented file.
    scan_pos: u64,
    /// The scan stopped at an incomplete box (a file still being written).
    scan_waiting: bool,
    /// Every fragment has been read.
    scan_done: bool,
    /// A top-level box runs past the end of the file.
    cut_short: bool,
    scratch: Vec<u8>,
}

/// A top-level box header.
struct Head {
    kind: [u8; 4],
    head: u64,
    /// Total size (`None`: to the end of an unknown-length source).
    size: Option<u64>,
}

impl Mp4Demuxer {
    pub fn open(src: Box<dyn Source>, format: Format) -> Result<Mp4Demuxer> {
        let len = src.len();
        let mut d = Mp4Demuxer {
            src,
            pos: u64::MAX,
            len,
            format,
            tracks: Vec::new(),
            traks: Vec::new(),
            st: Vec::new(),
            movie_tb: Timebase::per_second(1000),
            movie_duration: 0,
            metadata: Metadata::default(),
            warnings: Vec::new(),
            fragmented: false,
            scan_pos: 0,
            scan_waiting: false,
            scan_done: false,
            cut_short: false,
            scratch: Vec::new(),
        };
        let mut pos = 0u64;
        let mut first_moof = None;
        let mut moov = None;
        // Top-level boxes up to the end, or to the first fragment once the movie header is in.
        while let Some(h) = d.head_at(pos)? {
            let Some(size) = h.size else { break };
            if !plausible_kind(h.kind) || size < h.head {
                d.warn("damaged data between boxes was skipped".into());
                break;
            }
            if d.len.is_some_and(|l| pos.saturating_add(size) > l) {
                d.cut_short = true;
            }
            match &h.kind {
                b"moov" if moov.is_none() => {
                    let body_len = size - h.head;
                    if body_len > MAX_MOOV {
                        return Err(Error::Invalid("the movie header is too large".into()));
                    }
                    moov = Some(Bytes::from(d.read_body(pos + h.head, body_len)?));
                }
                b"moof" => {
                    first_moof.get_or_insert(pos);
                    if moov.is_some() {
                        break;
                    }
                }
                _ => {}
            }
            pos = pos.saturating_add(size);
        }
        let Some(moov) = moov else {
            if first_moof.is_some() {
                return Err(Error::Invalid(
                    "a fragmented recording without its movie header (moov): its tracks can't be read".into(),
                ));
            }
            return Err(Error::Invalid("no movie header (moov): the recording was not finished".into()));
        };
        d.parse_moov(&moov)?;
        if d.fragmented {
            d.scan_pos = first_moof.unwrap_or(pos);
            // The first fragments now (they hold each track's start); the rest as they're read.
            d.scan_fragments(2)?;
            d.estimate_fragment_ends()?;
            d.fragment_start_shift();
        }
        d.finish_tracks();
        d.read_chapter_tracks();
        Ok(d)
    }

    fn warn(&mut self, w: String) {
        if !self.warnings.contains(&w) {
            tracing::debug!("mp4: {w}");
            self.warnings.push(w);
        }
    }

    fn current_len(&mut self) -> Option<u64> {
        if let Some(l) = self.src.len() {
            self.len = Some(l);
        }
        self.len
    }

    /// Positions the source at `offset`, reading through small gaps.
    fn goto(&mut self, offset: u64) -> io::Result<()> {
        if self.pos == offset {
            return Ok(());
        }
        if self.pos != u64::MAX && offset > self.pos && offset - self.pos <= READ_THROUGH {
            let gap = (offset - self.pos) as usize;
            self.scratch.resize(gap, 0);
            let mut scratch = std::mem::take(&mut self.scratch);
            let r = self.src.read_exact(&mut scratch);
            self.scratch = scratch;
            match r {
                Ok(()) => {
                    self.pos = offset;
                    return Ok(());
                }
                Err(e) => {
                    self.pos = u64::MAX;
                    return Err(e);
                }
            }
        }
        self.pos = u64::MAX;
        self.src.seek(SeekFrom::Start(offset))?;
        self.pos = offset;
        Ok(())
    }

    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        self.goto(offset)?;
        match self.src.read_exact(buf) {
            Ok(()) => {
                self.pos = offset + buf.len() as u64;
                Ok(())
            }
            Err(e) => {
                self.pos = u64::MAX;
                Err(e)
            }
        }
    }

    /// Reads up to `n` bytes at `offset` (fewer at the end of the source).
    fn read_body(&mut self, offset: u64, n: u64) -> Result<Vec<u8>> {
        let n = match self.len {
            Some(l) => n.min(l.saturating_sub(offset)),
            None => n,
        };
        let n = usize::try_from(n).map_err(|_| Error::Invalid("box too large".into()))?;
        self.goto(offset)?;
        let mut v = Vec::new();
        match (&mut self.src).take(n as u64).read_to_end(&mut v) {
            Ok(_) => {
                self.pos = offset + v.len() as u64;
                Ok(v)
            }
            Err(e) => {
                self.pos = u64::MAX;
                Err(e.into())
            }
        }
    }

    /// The box header at `pos`, `None` at the end of the source.
    fn head_at(&mut self, pos: u64) -> Result<Option<Head>> {
        let len = self.len;
        if len.is_some_and(|l| pos + 8 > l) {
            return Ok(None);
        }
        let mut h = [0u8; 16];
        match self.read_at(pos, &mut h[..8]) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
            Err(e) => return Err(e.into()),
        }
        let kind = [h[4], h[5], h[6], h[7]];
        let size32 = u32::from_be_bytes([h[0], h[1], h[2], h[3]]) as u64;
        let (head, size) = match size32 {
            1 => {
                match self.read_at(pos + 8, &mut h[8..16]) {
                    Ok(()) => {}
                    Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
                    Err(e) => return Err(e.into()),
                }
                (16, Some(u64::from_be_bytes([h[8], h[9], h[10], h[11], h[12], h[13], h[14], h[15]])))
            }
            0 => (8, len.map(|l| l - pos)),
            s => (8, Some(s)),
        };
        Ok(Some(Head { kind, head, size }))
    }

    fn parse_moov(&mut self, moov: &Bytes) -> Result<()> {
        let mut creation = None;
        if let Some(mvhd) = find(moov, b"mvhd") {
            let mut b = Buf::new(mvhd);
            if let Some((v, _)) = b.version_flags() {
                let (c, ts, dur) = if v == 1 {
                    (b.u64(), b.skip(8).and_then(|_| b.u32()), b.u64())
                } else {
                    (b.u32().map(|x| x as u64), b.skip(4).and_then(|_| b.u32()), b.u32().map(|x| x as u64))
                };
                creation = c;
                if let Some(ts) = ts.filter(|&t| t > 0) {
                    self.movie_tb = Timebase::per_second(ts);
                }
                self.movie_duration = dur.unwrap_or(0);
            }
        }
        let qt = self.format == Format::Mov;
        let mut warns = Vec::new();
        for b in children(moov).filter(|b| &b.kind == b"trak") {
            match trak::parse(moov, b.body, qt, &mut |w| warns.push(w)) {
                Some(t) if t.timescale > 0 => self.traks.push(t),
                _ => warns.push("a track that can't be read was left out".into()),
            }
        }
        for w in warns {
            self.warn(w);
        }
        let mut trex = Vec::new();
        if let Some(mvex) = find(moov, b"mvex") {
            self.fragmented = true;
            for b in children(mvex).filter(|b| &b.kind == b"trex") {
                let mut r = Buf::new(b.body);
                if r.version_flags().is_none() {
                    continue;
                }
                let (Some(id), Some(_desc), Some(duration), Some(size), Some(flags)) =
                    (r.u32(), r.u32(), r.u32(), r.u32(), r.u32())
                else {
                    continue;
                };
                trex.push((id, Trex { duration, size, flags }));
            }
            if let Some(mehd) = find(mvex, b"mehd") {
                let mut b = Buf::new(mehd);
                if let Some((v, _)) = b.version_flags() {
                    let d = if v == 1 { b.u64() } else { b.u32().map(|x| x as u64) };
                    if let Some(d) = d.filter(|&d| d > 0) {
                        self.movie_duration = self.movie_duration.max(d);
                    }
                }
            }
        }
        let mm = meta::parse(moov, creation);
        self.metadata = mm.meta;
        let smpb = mm.itun_smpb;

        let traks = std::mem::take(&mut self.traks);
        let mut smpb_used = false;
        for t in &traks {
            let tb = Timebase::per_second(t.timescale);
            let mut warns = Vec::new();
            let mut edits = match &t.edits {
                Some(e) => EditMap::new(e, self.movie_tb, tb, &t.handler != b"soun", &mut |w| warns.push(w)),
                None => EditMap::default(),
            };
            let has_edits = !edits.is_identity();
            for w in warns {
                self.warn(w);
            }
            let entry = t.entry.as_ref();
            let codec = entry.and_then(|e| e.codec.clone());
            let audio = &t.handler == b"soun";
            // Gapless numbers from iTunes when there's no edit list: priming and length in the
            // track's own samples (the core rate for HE-AAC, as Apple's encoder writes them).
            if !has_edits
                && audio
                && !smpb_used
                && matches!(codec, Some(Codec::Aac))
                && let Some((priming, _padding, length)) = smpb
            {
                let length = length.min(i64::MAX as u64 / 2) as i64;
                edits = EditMap::shift(priming as i64, (length > 0).then_some(length));
                smpb_used = true;
            }
            let roll = t.roll.unwrap_or(match codec {
                Some(Codec::Aac) | Some(Codec::Mp3) | Some(Codec::Ac3) | Some(Codec::Eac3) => 1,
                Some(Codec::Opus) => {
                    // 80 ms of packets.
                    let d = t.index.typical_delta().max(1) as u64;
                    (t.timescale as u64 * 80 / 1000).div_ceil(d).min(64) as u32
                }
                _ => 0,
            });
            let pcm_frame_bytes =
                if matches!(codec, Some(Codec::Pcm(_))) { entry.and_then(|e| e.pcm_frame_bytes) } else { None };
            let trex = trex.iter().find(|(id, _)| *id == t.id).map(|x| x.1).unwrap_or_default();
            self.st.push(TrackState {
                id: t.id,
                index: Index::empty(),
                full: false,
                edits,
                timescale: t.timescale,
                start: 0,
                skips: Vec::new(),
                cur: Cursor::default(),
                selected: true,
                ended: false,
                pcm_frame_bytes,
                roll: if audio { roll } else { 0 },
                trex,
                frag_dts: 0,
                has_edits,
                dts_shift: 0,
                end_hint: None,
            });
        }
        // The (light) index lives in the track state from here on.
        self.traks = traks;
        for (t, s) in self.traks.iter_mut().zip(self.st.iter_mut()) {
            s.index = std::mem::replace(&mut t.index, Index::empty());
        }
        // Fragments add to the full index from the start.
        if self.fragmented {
            for k in 0..self.st.len() {
                self.ensure_full(k);
                self.st[k].frag_dts = self.st[k].index.end_dts;
            }
        }
        Ok(())
    }

    /// Reads top-level boxes from `scan_pos`, taking in `moof`s until `max` of them added
    /// samples or the file ends (then `scan_done`, unless the last box is still being written).
    fn scan_fragments(&mut self, max: usize) -> Result<bool> {
        let mut added = false;
        let mut taken = 0;
        self.scan_waiting = false;
        self.scan_done = false;
        self.current_len();
        let mut pos = self.scan_pos;
        while let Some(h) = self.head_at(pos)? {
            let Some(size) = h.size else { break };
            if !plausible_kind(h.kind) || size < h.head {
                match self.resync(pos + 1)? {
                    Some(p) => {
                        self.warn("damaged data between fragments was skipped".into());
                        pos = p;
                        continue;
                    }
                    None => {
                        self.warn("damaged data at the end of the file was skipped".into());
                        break;
                    }
                }
            }
            let end = pos.saturating_add(size);
            let complete = self.len.is_none_or(|l| end <= l);
            if &h.kind == b"moof" {
                if !complete {
                    self.scan_waiting = true;
                    break;
                }
                if size - h.head > MAX_MOOF {
                    self.warn("a movie fragment too large to read was skipped".into());
                } else {
                    let body = self.read_body(pos + h.head, size - h.head)?;
                    let (more, _) = self.parse_moof(pos, &body, false);
                    added |= more;
                    taken += more as usize;
                }
            } else if !complete {
                // A cut-short `mdat` (or anything else): whatever samples it holds are read up to
                // the file's end; a growing file may complete it.
                self.scan_waiting = &h.kind == b"mdat";
                if !self.scan_waiting {
                    break;
                }
                // Stay at this box: it isn't complete yet.
                break;
            }
            pos = end;
            if taken >= max {
                self.scan_pos = pos;
                return Ok(added);
            }
        }
        self.scan_pos = pos;
        self.scan_done = !self.scan_waiting;
        Ok(added)
    }

    /// Scans fragments until every selected track's index reaches presentation time `ns` (or
    /// the file ends).
    fn scan_until(&mut self, ns: i64) -> Result<()> {
        while self.fragmented && !self.scan_done && !self.scan_waiting {
            let short = self
                .st
                .iter()
                .any(|s| s.selected && Timebase::per_second(s.timescale).to_ns(s.edits.map(s.index.end_dts).0) <= ns);
            if !short {
                break;
            }
            self.scan_fragments(16)?;
        }
        self.refresh_fragment_tracks();
        Ok(())
    }

    /// Track counts, lengths and read positions after more fragments came in.
    fn refresh_fragment_tracks(&mut self) {
        for s in &mut self.st {
            // A cursor at the old end points past the last chunk: place it again.
            s.cur = s.index.cursor(s.cur.i);
        }
        for k in 0..self.st.len().min(self.tracks.len()) {
            self.tracks[k].samples = (!self.fragmented || self.scan_done).then_some(self.st[k].index.n as u64);
            self.tracks[k].duration = self.track_duration(k);
        }
    }

    /// Where a fragmented file's tracks end, from its last `moof` (found through `mfra`, or by
    /// its bytes near the end), without reading the fragments between.
    fn estimate_fragment_ends(&mut self) -> Result<()> {
        let Some(len) = self.len else { return Ok(()) };
        if self.scan_done || len <= self.scan_pos {
            return Ok(());
        }
        let mut last: Option<u64> = None;
        // `mfro` closes the file with the size of `mfra`, whose `tfra`s list fragment offsets.
        if len >= 16 {
            let tail = self.read_body(len - 16, 16)?;
            if tail.len() == 16 && &tail[4..8] == b"mfro" {
                let size = u32::from_be_bytes([tail[12], tail[13], tail[14], tail[15]]) as u64;
                if size >= 16 && size <= len && size <= MAX_MOOF {
                    let mfra = self.read_body(len - size, size)?;
                    if mfra.len() >= 8 && &mfra[4..8] == b"mfra" {
                        last = last_moof_from_mfra(&mfra[8..]).filter(|&o| o < len && o >= self.scan_pos);
                    }
                }
            }
        }
        if last.is_none() {
            // The last `moof` by its bytes, in the last 16 MB.
            let window = (16u64 << 20).min(len - self.scan_pos);
            let from = len - window;
            let block = self.read_body(from, window)?;
            let mut i = block.len().saturating_sub(12);
            while i >= 4 {
                if &block[i..i + 4] == b"moof" && &block[i + 8..i + 12] == b"mfhd" {
                    last = Some(from + i as u64 - 4);
                    break;
                }
                i -= 1;
            }
        }
        let Some(at) = last else { return Ok(()) };
        let Some(h) = self.head_at(at)? else { return Ok(()) };
        let Some(size) = h.size else { return Ok(()) };
        if &h.kind != b"moof" || size < h.head || size - h.head > MAX_MOOF || at + size > len {
            return Ok(());
        }
        let body = self.read_body(at + h.head, size - h.head)?;
        let (_, ends) = self.parse_moof(at, &body, true);
        for (t, end) in ends {
            let s = &mut self.st[t];
            s.end_hint = Some(s.end_hint.map_or(end, |e| e.max(end)));
        }
        Ok(())
    }

    /// Finds the next `moof` header from `from` by its bytes.
    fn resync(&mut self, from: u64) -> Result<Option<u64>> {
        const BLOCK: u64 = 1 << 20;
        let mut at = from;
        loop {
            let Some(len) = self.len else { return Ok(None) };
            if at + 16 > len {
                return Ok(None);
            }
            let block = self.read_body(at, BLOCK + 16)?;
            if block.len() < 16 {
                return Ok(None);
            }
            for i in 4..block.len().saturating_sub(12) {
                if &block[i..i + 4] == b"moof" && &block[i + 8..i + 12] == b"mfhd" {
                    let size = u32::from_be_bytes([block[i - 4], block[i - 3], block[i - 2], block[i - 1]]);
                    if size >= 24 {
                        return Ok(Some(at + i as u64 - 4));
                    }
                }
            }
            at += BLOCK;
        }
    }

    /// Takes in one `moof`: each `traf`'s runs appended to its track's index. `dry` only works
    /// out where each track's runs end in time (for fragments with `tfdt`), changing nothing.
    fn parse_moof(&mut self, moof_pos: u64, body: &[u8], dry: bool) -> (bool, Vec<(usize, i64)>) {
        let mut added = false;
        let mut ends = Vec::new();
        let mut prev_end: Option<u64> = None;
        for traf in children(body).filter(|b| &b.kind == b"traf") {
            let Some(tfhd) = find(traf.body, b"tfhd") else { continue };
            let mut b = Buf::new(tfhd);
            let Some((_, flags)) = b.version_flags() else { continue };
            let Some(id) = b.u32() else { continue };
            let Some(t) = self.st.iter().position(|s| s.id == id) else { continue };
            let trex = self.st[t].trex;
            let base_offset = if flags & 1 != 0 { b.u64() } else { None };
            if flags & 2 != 0 {
                b.u32();
            }
            let def_dur = if flags & 8 != 0 { b.u32().unwrap_or(trex.duration) } else { trex.duration };
            let def_size = if flags & 0x10 != 0 { b.u32().unwrap_or(trex.size) } else { trex.size };
            let def_flags = if flags & 0x20 != 0 { b.u32().unwrap_or(trex.flags) } else { trex.flags };
            let mut data = match base_offset {
                Some(o) => o,
                None if flags & 0x20000 != 0 => moof_pos,
                None => prev_end.unwrap_or(moof_pos),
            };
            let base = data;
            let mut dts = self.st[t].frag_dts;
            if dry && find(traf.body, b"tfdt").is_none() {
                continue;
            }
            if let Some(tfdt) = find(traf.body, b"tfdt") {
                let mut b = Buf::new(tfdt);
                if let Some((v, _)) = b.version_flags() {
                    let t = if v == 1 { b.u64() } else { b.u32().map(|x| x as u64) };
                    if let Some(t) = t {
                        dts = t.min(i64::MAX as u64 / 2) as i64;
                    }
                }
            }
            let mut samples = Vec::new();
            for trun in children(traf.body).filter(|b| &b.kind == b"trun") {
                let mut b = Buf::new(trun.body);
                let Some((v, tf)) = b.version_flags() else { continue };
                let Some(count) = b.u32() else { continue };
                let offset = if tf & 1 != 0 { b.i32() } else { None };
                let first_flags = if tf & 4 != 0 { b.u32() } else { None };
                let per = ((tf & 0x100 != 0) as usize
                    + (tf & 0x200 != 0) as usize
                    + (tf & 0x400 != 0) as usize
                    + (tf & 0x800 != 0) as usize)
                    * 4;
                let count =
                    b.remaining().checked_div(per).map_or(count.min(1 << 16) as usize, |m| (count as usize).min(m));
                if let Some(o) = offset {
                    data = (base as i64).saturating_add(o as i64).max(0) as u64;
                }
                samples.clear();
                samples.reserve(count);
                let mut run_bytes = 0u64;
                let mut run_dur = 0i64;
                for k in 0..count {
                    let dur = if tf & 0x100 != 0 { b.u32().unwrap_or(def_dur) } else { def_dur };
                    let size = if tf & 0x200 != 0 { b.u32().unwrap_or(def_size) } else { def_size };
                    let fl = if tf & 0x400 != 0 {
                        b.u32().unwrap_or(def_flags)
                    } else if k == 0 {
                        first_flags.unwrap_or(def_flags)
                    } else {
                        def_flags
                    };
                    let cts = if tf & 0x800 != 0 {
                        let c = b.u32().unwrap_or(0);
                        // Version 0 says unsigned; writers put negative offsets there too.
                        let _ = v;
                        c as i32
                    } else {
                        0
                    };
                    let sync = fl & 0x0001_0000 == 0;
                    samples.push((size, dur, sync, cts));
                    run_bytes += size as u64;
                    run_dur += dur as i64;
                }
                if !dry {
                    self.st[t].index.push_run(data, dts, &samples);
                    added |= !samples.is_empty();
                }
                data += run_bytes;
                dts += run_dur;
            }
            if dry {
                ends.push((t, dts));
            } else {
                self.st[t].frag_dts = dts;
            }
            prev_end = Some(data);
        }
        (added, ends)
    }

    /// A fragmented file without edit lists whose fragments start late (a live recording cut
    /// from a longer one): every track moves back by the earliest start, keeping their sync.
    fn fragment_start_shift(&mut self) {
        if self.st.iter().any(|s| s.has_edits) {
            return;
        }
        let starts: Vec<i64> = self
            .st
            .iter()
            .filter(|s| s.index.n > 0)
            .map(|s| Timebase::per_second(s.timescale).to_ns(s.index.dts(0)))
            .collect();
        let Some(&min_ns) = starts.iter().min() else { return };
        if min_ns <= 0 {
            return;
        }
        for s in &mut self.st {
            let shift = Timebase::per_second(s.timescale).from_ns(min_ns);
            s.edits = EditMap::shift(shift, None);
        }
    }

    /// The public [`Track`] descriptions (from the light index unless the track was read).
    fn finish_tracks(&mut self) {
        let mut tracks = Vec::with_capacity(self.st.len());
        let chapter_ids: Vec<u32> = self.traks.iter().flat_map(|t| t.chapters.iter().copied()).collect();
        for k in 0..self.st.len() {
            self.prepare(k);
            let chapter = chapter_ids.contains(&self.st[k].id);
            tracks.push(self.describe(k, chapter));
        }
        self.tracks = tracks;
    }

    /// Builds track `k`'s full index from its sample tables, if it hasn't been.
    fn ensure_full(&mut self, k: usize) {
        if self.st[k].full {
            return;
        }
        let mut warns = Vec::new();
        let mut index = match self.traks[k].stbl.take() {
            Some(stbl) => trak::build_index(&stbl, false, &mut |w| warns.push(w)),
            None => Index::empty(),
        };
        for w in warns {
            self.warn(w);
        }
        if let Some(fb) = self.st[k].pcm_frame_bytes {
            index.sizes = index::Sizes::Const(fb);
        }
        self.st[k].index = index;
        self.st[k].full = true;
        self.prepare(k);
        if let Some(t) = self.tracks.get_mut(k) {
            t.samples = Some(self.st[k].index.n as u64);
        }
    }

    /// Where track `k` starts reading and the sample ranges skipped between edit segments.
    fn prepare(&mut self, k: usize) {
        {
            let start = restart(&self.st[k], self.st[k].edits.first_media());
            let start = {
                let s = &self.st[k];
                // A short pre-roll is read from the start, as the file has it.
                if s.index.dts(start) - s.index.dts(0) < s.timescale as i64 { 0 } else { start }
            };
            let mut skips = Vec::new();
            {
                let s = &self.st[k];
                for w in s.edits.segs.windows(2) {
                    let Some(prev_end) = w[0].media_end else { continue };
                    if w[1].media > prev_end {
                        let mut a = s.index.sample_at_dts(prev_end);
                        if s.index.dts(a) < prev_end {
                            a += 1;
                        }
                        let b = restart(s, w[1].media);
                        if a < b {
                            skips.push((a, b));
                        }
                    }
                }
            }
            let s = &mut self.st[k];
            s.start = start;
            s.skips = skips;
            s.dts_shift = s.index.min_cts() as i64;
            s.cur = s.index.cursor(start);
        }
    }

    fn describe(&self, k: usize, chapter: bool) -> Track {
        let t = &self.traks[k];
        let s = &self.st[k];
        let entry = t.entry.clone().unwrap_or_default();
        let codec = entry.codec.clone().unwrap_or(Codec::Unknown(boxes::fourcc_str(entry.fourcc)));
        let mut kind = match &t.handler {
            b"vide" => TrackKind::Video,
            b"soun" => TrackKind::Audio,
            b"text" | b"sbtl" | b"subt" => TrackKind::Subtitle,
            b"clcp" | b"tmcd" | b"meta" | b"hint" => TrackKind::Data,
            _ => entry.kind.unwrap_or(TrackKind::Data),
        };
        if chapter {
            kind = TrackKind::Data;
        }
        let tb = Timebase::per_second(t.timescale);
        let duration = self.track_duration(k);
        let video = (kind == TrackKind::Video).then(|| {
            let params = headers::video_params(&codec, &entry.config);
            let (mut w, mut h) = (entry.width, entry.height);
            if w == 0 || h == 0 {
                (w, h) = params.as_ref().and_then(|p| p.size).unwrap_or(t.tkhd_size);
            }
            let (rotation, flip) = rotation(t.matrix);
            let colour = match entry.colr {
                Some(mut c) => {
                    if !entry.colr_has_range {
                        c.full_range = params.as_ref().and_then(|p| p.full_range).unwrap_or(false);
                    }
                    Some(c)
                }
                None => params
                    .as_ref()
                    .and_then(|p| p.colour.or(p.full_range.map(|f| Colour { full_range: f, ..Colour::UNSPECIFIED }))),
            }
            .unwrap_or_default();
            let n = s.index.n as u64;
            let total = s.index.total_duration();
            let frame_rate = if n > 0 && total > 0 {
                Some(headers::reduce(n * t.timescale as u64, total as u64))
            } else {
                params.as_ref().and_then(|p| p.frame_rate)
            };
            VideoInfo {
                width: w,
                height: h,
                rotation,
                flip,
                pixel_aspect: entry
                    .pasp
                    .or(params.as_ref().and_then(|p| p.sample_aspect))
                    .unwrap_or(Rational::new(1, 1)),
                colour,
                frame_rate,
                bit_depth: params.as_ref().map(|p| p.bit_depth).unwrap_or(8),
                chroma_shift: params.as_ref().map(|p| p.chroma_shift).unwrap_or((1, 1)),
                alpha: entry.alpha,
            }
        });
        let audio = (kind == TrackKind::Audio).then(|| {
            let params = headers::audio_params(&codec, &entry.config);
            let rate = params.as_ref().map(|p| p.rate).filter(|&r| r > 0).unwrap_or(if entry.rate > 0 {
                entry.rate
            } else {
                t.timescale
            });
            // Samples decoded before the first one shown, from where reading starts.
            let lead = s.edits.first_media() - s.index.dts(s.start);
            let priming = if s.edits.first_pres() == 0 && lead > 0 {
                tb.rescale(lead, Timebase::per_second(rate)).clamp(0, u32::MAX as i64) as u32
            } else {
                0
            };
            AudioInfo {
                rate,
                channels: params.as_ref().map(|p| p.channels).filter(|&c| c > 0).unwrap_or(entry.channels),
                bits: params.as_ref().map(|p| p.bits).filter(|&b| b > 0).unwrap_or(entry.bits),
                frame_samples: if s.pcm_frame_bytes.is_some() {
                    0
                } else {
                    params.as_ref().map(|p| p.frame_samples).unwrap_or(0)
                },
                priming,
            }
        });
        let title = t
            .udta_name
            .clone()
            .filter(|n| !is_default_name(n))
            .or_else(|| t.handler_name.clone().filter(|n| !is_default_name(n)));
        Track {
            index: k,
            id: t.id as u64,
            kind,
            codec,
            config: entry.config.clone(),
            alpha_config: entry.alpha_config.clone(),
            timebase: tb,
            duration,
            samples: (!self.fragmented || self.scan_done).then_some(s.index.n as u64),
            video,
            audio,
            language: t.language.clone(),
            title,
            default: t.enabled,
        }
    }

    /// A track's presentation length: the edits' end, or the media's.
    fn track_duration(&self, k: usize) -> Option<i64> {
        let s = &self.st[k];
        if let Some(e) = s.edits.end {
            return Some(e);
        }
        if s.index.n == 0 {
            let d = self.traks[k].media_duration;
            return (d > 0).then_some(d.min(i64::MAX as u64) as i64);
        }
        let end_dts = s.index.end_dts.max(s.end_hint.unwrap_or(0));
        if s.edits.is_identity() {
            return Some(end_dts);
        }
        let (start, _) = s.edits.map(s.edits.first_media());
        let rest = end_dts - s.edits.first_media().max(s.index.dts(0));
        Some(start + rest.max(0))
    }

    /// Reads the chapter text tracks' samples into the metadata's chapters.
    fn read_chapter_tracks(&mut self) {
        let ids: Vec<u32> = self.traks.iter().flat_map(|t| t.chapters.iter().copied()).collect();
        let Some(k) = ids.iter().find_map(|id| self.st.iter().position(|s| s.id == *id)) else { return };
        self.ensure_full(k);
        let mut chapters = Vec::new();
        let n = self.st[k].index.n.min(1000);
        let mut c = self.st[k].index.cursor(0);
        for _ in 0..n {
            let Some(smp) = self.st[k].index.sample(&c) else { break };
            self.st[k].index.advance(&mut c);
            let size = smp.size.min(4096) as usize;
            if size < 2 || self.len.is_some_and(|l| smp.offset + size as u64 > l) {
                continue;
            }
            let mut buf = vec![0u8; size];
            if self.read_at(smp.offset, &mut buf).is_err() {
                break;
            }
            let len = (u16::from_be_bytes([buf[0], buf[1]]) as usize).min(size - 2);
            let text = &buf[2..2 + len];
            let title = if text.starts_with(&[0xfe, 0xff]) {
                let u: Vec<u16> = text[2..].as_chunks::<2>().0.iter().map(|c| u16::from_be_bytes(*c)).collect();
                String::from_utf16_lossy(&u)
            } else {
                String::from_utf8_lossy(text).into_owned()
            };
            let s = &self.st[k];
            let (pts, _) = s.edits.map(smp.dts + smp.cts as i64);
            chapters.push((Timebase::per_second(s.timescale).to_ns(pts), title));
        }
        if !chapters.is_empty() {
            self.metadata.chapters = chapters;
        }
    }

    /// Lands track `k` on a sync sample for presentation time `ts`; returns its pts.
    fn seek_track(&mut self, k: usize, ts: i64, mode: SeekMode) -> i64 {
        let s = &mut self.st[k];
        s.ended = false;
        let ix = &s.index;
        let media = s.edits.unmap(ts);
        let n = ix.n;
        let i = match ix.sync_list() {
            None => {
                // Every sample is a sync sample (audio): the one holding the time.
                let mut i = ix.sample_at_dts(media);
                match mode {
                    SeekMode::SyncBefore => i = i.saturating_sub(s.roll),
                    SeekMode::SyncAfter => {
                        if i < n && ix.pts_media(i) < media {
                            i += 1;
                        }
                    }
                }
                i
            }
            Some(list) => match mode {
                SeekMode::SyncBefore => {
                    let p = list.partition_point(|&x| ix.pts_media(x) <= media);
                    list.get(p.saturating_sub(1)).copied().unwrap_or(0)
                }
                SeekMode::SyncAfter => {
                    let p = list.partition_point(|&x| ix.pts_media(x) < media);
                    list.get(p).copied().unwrap_or(n)
                }
            },
        };
        let i = i.max(s.start).min(n);
        s.cur = ix.cursor(i);
        if i >= n {
            return self.tracks.get(k).and_then(|t| t.duration).unwrap_or(0);
        }
        s.edits.map(ix.pts_media(i)).0
    }

    /// The next selected track to read from, by file offset.
    fn next_track(&self) -> Option<usize> {
        let mut best: Option<(u64, usize)> = None;
        for (k, s) in self.st.iter().enumerate() {
            if !s.selected || s.ended || s.cur.i >= s.index.n {
                continue;
            }
            let off = s.index.offset(&s.cur);
            if best.is_none_or(|(o, _)| off < o) {
                best = Some((off, k));
            }
        }
        best.map(|(_, k)| k)
    }
}

/// The sample to start decoding from to show media time `media`: the last sync sample at or
/// before it (audio: the one holding it, less the pre-roll).
fn restart(s: &TrackState, media: i64) -> u32 {
    let ix = &s.index;
    if ix.n == 0 {
        return 0;
    }
    match ix.sync_list() {
        None => ix.sample_at_dts(media).saturating_sub(s.roll),
        Some(list) => {
            let p = list.partition_point(|&x| ix.pts_media(x) <= media);
            list.get(p.saturating_sub(1)).copied().unwrap_or(0)
        }
    }
}

/// The `tkhd` matrix as a quarter turn and a mirror.
fn rotation(m: [i32; 4]) -> (Rotation, bool) {
    let [a, b, c, d] = m.map(|x| x as f64 / 65536.0);
    let flip = a * d - b * c < 0.0;
    // Mirrored left to right first, then rotated: undo the mirror on the first column.
    let (x, y) = if flip { (-a, -b) } else { (a, b) };
    if x == 0.0 && y == 0.0 {
        return (Rotation::None, flip);
    }
    let deg = y.atan2(x).to_degrees().round() as i32;
    (Rotation::from_degrees(deg), flip)
}

impl Demuxer for Mp4Demuxer {
    fn format(&self) -> Format {
        self.format
    }

    fn tracks(&self) -> &[Track] {
        &self.tracks
    }

    fn duration_ns(&self) -> Option<i64> {
        let from_tracks = self
            .tracks
            .iter()
            .filter(|t| matches!(t.kind, TrackKind::Video | TrackKind::Audio))
            .filter_map(|t| t.duration.map(|d| t.timebase.to_ns(d)))
            .max();
        from_tracks.or_else(|| (self.movie_duration > 0).then(|| self.movie_tb.to_ns(self.movie_duration as i64)))
    }

    fn select(&mut self, tracks: &[usize]) {
        for (k, s) in self.st.iter_mut().enumerate() {
            s.selected = tracks.contains(&k);
        }
    }

    fn read(&mut self) -> Result<Option<Packet>> {
        for k in 0..self.st.len() {
            if self.st[k].selected && !self.st[k].full {
                self.ensure_full(k);
            }
        }
        loop {
            let Some(k) = self.next_track() else {
                if self.fragmented {
                    let before = self.scan_pos;
                    let more = self.scan_fragments(1)?;
                    self.refresh_fragment_tracks();
                    // More samples, or more of the file still to look through.
                    if more || (!self.scan_done && !self.scan_waiting && self.scan_pos > before) {
                        continue;
                    }
                }
                return Ok(None);
            };
            let s = &mut self.st[k];
            if let Some(&(_, b)) = s.skips.iter().find(|&&(a, b)| s.cur.i >= a && s.cur.i < b) {
                s.cur = s.index.cursor(b);
                continue;
            }
            let Some(smp) = s.index.sample(&s.cur) else {
                s.cur = s.index.cursor(s.index.n);
                continue;
            };
            let (count, size) = match s.pcm_frame_bytes {
                Some(fb) => {
                    let n = s.index.contiguous(&s.cur).clamp(1, PCM_PACKET_FRAMES);
                    (n, n as u64 * fb as u64)
                }
                None => (1, smp.size as u64),
            };
            s.index.advance_by(&mut s.cur, count);
            let (pts, rate) = s.edits.map(smp.dts + smp.cts as i64);
            let dts = pts - EditMap::scale(smp.cts as i64 - s.dts_shift, rate);
            let duration = EditMap::scale(smp.duration as i64 * count as i64, rate);
            if s.edits.end.is_some_and(|e| dts >= e) {
                s.ended = true;
                continue;
            }
            if size > MAX_SAMPLE {
                self.warn("a sample too large to be real was skipped".into());
                continue;
            }
            let end = smp.offset.saturating_add(size);
            if self.len.is_some_and(|l| end > l) && self.current_len().is_some_and(|l| end > l) {
                // A fragmented file cut inside a sample is still being written (or stopped).
                let growing = self.fragmented && (self.scan_waiting || smp.offset < self.len.unwrap_or(0));
                let msg = if growing || self.cut_short {
                    "the file is cut short: reading stopped at the last whole sample"
                } else {
                    "samples placed past the end of the file were skipped"
                };
                self.warn(msg.into());
                if growing {
                    // A file still being written: come back to this sample later.
                    let s = &mut self.st[k];
                    s.cur = s.index.cursor(s.cur.i - count);
                    return Ok(None);
                }
                continue;
            }
            let mut data = vec![0u8; size as usize];
            match self.read_at(smp.offset, &mut data) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => {
                    self.warn("the file is cut short: reading stopped at the last whole sample".into());
                    continue;
                }
                Err(e) => return Err(e.into()),
            }
            return Ok(Some(Packet {
                track: k,
                pts,
                dts,
                duration,
                keyframe: smp.sync,
                data: Bytes::from(data),
                alpha: None,
            }));
        }
    }

    fn seek(&mut self, track: usize, ts: i64, mode: SeekMode) -> Result<i64> {
        if track >= self.st.len() {
            return Err(Error::Invalid(format!("no track {track}")));
        }
        for k in 0..self.st.len() {
            if k == track || self.st[k].selected {
                self.ensure_full(k);
            }
        }
        if self.fragmented {
            let ns = self.tracks[track].timebase.to_ns(ts);
            self.scan_until(ns.saturating_add(1_000_000_000))?;
        }
        let pts = self.seek_track(track, ts, mode);
        let ns = self.tracks[track].timebase.to_ns(pts);
        for k in 0..self.st.len() {
            if k != track && self.st[k].selected {
                let tts = self.tracks[k].timebase.from_ns(ns);
                self.seek_track(k, tts, SeekMode::SyncBefore);
            }
        }
        Ok(pts)
    }

    fn metadata(&self) -> Metadata {
        self.metadata.clone()
    }

    fn warnings(&self) -> Vec<String> {
        self.warnings.clone()
    }
}

/// The largest `moof` offset a `mfra` box's `tfra`s list.
fn last_moof_from_mfra(mfra: &[u8]) -> Option<u64> {
    let mut best = None;
    for b in children(mfra).filter(|b| &b.kind == b"tfra") {
        let mut r = Buf::new(b.body);
        let Some((v, _)) = r.version_flags() else { continue };
        let (Some(_id), Some(sizes), Some(n)) = (r.u32(), r.u32(), r.u32()) else { continue };
        let extra = ((sizes >> 4) & 3) as usize + ((sizes >> 2) & 3) as usize + (sizes & 3) as usize + 3;
        for _ in 0..n {
            let off = if v == 1 {
                r.u64();
                r.u64()
            } else {
                r.u32();
                r.u32().map(|x| x as u64)
            };
            let Some(off) = off else { break };
            if r.skip(extra).is_none() {
                break;
            }
            best = Some(best.map_or(off, |b: u64| b.max(off)));
        }
    }
    best
}
