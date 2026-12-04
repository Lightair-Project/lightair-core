//! MP4, MOV, M4A, 3GP: progressive and fragmented, from ISO/IEC 14496-12/14/15 and the QuickTime
//! File Format.
//!
//! Opening reads the top-level boxes' headers and the `moov` (wherever it is); a fragmented file's
//! `moof`s are read as they're reached, so a recording still being written opens and keeps
//! growing as it's read. Each track's sample tables become a compact [`index::Index`]; edit lists
//! and AAC priming are applied to the timestamps ([`edits`]); packets come out in file order
//! across the selected tracks.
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
/// The largest single sample.
const MAX_SAMPLE: u64 = 1 << 30;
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
                    moov = Some(d.read_body(pos + h.head, body_len)?);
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
            d.scan_fragments()?;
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
        let got = (&mut self.src).take(n as u64).read_to_end(&mut v);
        self.pos = u64::MAX;
        got?;
        Ok(v)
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

    fn parse_moov(&mut self, moov: &[u8]) -> Result<()> {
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
            match trak::parse(b.body, qt, &mut |w| warns.push(w)) {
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
                Some(e) => EditMap::new(e, self.movie_tb, tb, &mut |w| warns.push(w)),
                None => EditMap::default(),
            };
            let has_edits = !edits.is_identity();
            for w in warns {
                self.warn(w);
            }
            let entry = t.entry.as_ref();
            let codec = entry.and_then(|e| e.codec.clone());
            let audio = &t.handler == b"soun";
            // Gapless numbers from iTunes when there's no edit list: priming and length at the
            // decoder's output rate, in the track's timescale.
            if !has_edits
                && audio
                && !smpb_used
                && matches!(codec, Some(Codec::Aac))
                && let Some((priming, _padding, length)) = smpb
            {
                let rate = entry.map(|e| e.rate).filter(|&r| r > 0).unwrap_or(t.timescale);
                let out = Timebase::per_second(rate);
                let p = out.rescale(priming as i64, tb);
                let l = out.rescale(length.min(i64::MAX as u64) as i64, tb);
                edits = EditMap::shift(p, (length > 0).then_some(l));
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
            let mut index = t.index.clone();
            if let Some(fb) = pcm_frame_bytes {
                index.sizes = index::Sizes::Const(fb);
            }
            let trex = trex.iter().find(|(id, _)| *id == t.id).map(|x| x.1).unwrap_or_default();
            let frag_dts = index.end_dts;
            self.st.push(TrackState {
                id: t.id,
                index,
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
                frag_dts,
                has_edits,
                dts_shift: 0,
            });
        }
        // The index lives in the track state from here on.
        self.traks = traks
            .into_iter()
            .map(|mut t| {
                t.index = Index::empty();
                t
            })
            .collect();
        Ok(())
    }

    /// Reads top-level boxes from `scan_pos` to the end, taking in each `moof`.
    fn scan_fragments(&mut self) -> Result<bool> {
        let mut added = false;
        self.scan_waiting = false;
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
                    added |= self.parse_moof(pos, &body);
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
        }
        self.scan_pos = pos;
        Ok(added)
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

    /// Takes in one `moof`: each `traf`'s runs appended to its track's index.
    fn parse_moof(&mut self, moof_pos: u64, body: &[u8]) -> bool {
        let mut added = false;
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
                    b.remaining().checked_div(per).map_or(count.min(1 << 20) as usize, |m| (count as usize).min(m));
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
                        if v == 0 { c.min(i32::MAX as u32) as i32 } else { c as i32 }
                    } else {
                        0
                    };
                    let sync = fl & 0x0001_0000 == 0;
                    samples.push((size, dur, sync, cts));
                    run_bytes += size as u64;
                    run_dur += dur as i64;
                }
                let st = &mut self.st[t];
                st.index.push_run(data, dts, &samples);
                added |= !samples.is_empty();
                data += run_bytes;
                dts += run_dur;
            }
            self.st[t].frag_dts = dts;
            prev_end = Some(data);
        }
        added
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

    /// Where each track starts reading, the sample ranges skipped between edit segments, and
    /// the public [`Track`] descriptions.
    fn finish_tracks(&mut self) {
        let mut tracks = Vec::with_capacity(self.st.len());
        let chapter_ids: Vec<u32> = self.traks.iter().flat_map(|t| t.chapters.iter().copied()).collect();
        for k in 0..self.st.len() {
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
            let chapter = chapter_ids.contains(&s.id);
            tracks.push(self.describe(k, chapter));
        }
        self.tracks = tracks;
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
            .or_else(|| t.handler_name.clone().filter(|n| !DEFAULT_TRACK_NAMES.contains(&n.as_str())));
        Track {
            index: k,
            id: t.id as u64,
            kind,
            codec,
            config: entry.config.clone(),
            alpha_config: entry.alpha_config.clone(),
            timebase: tb,
            duration,
            samples: Some(s.index.n as u64),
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
        if s.edits.is_identity() {
            return Some(s.index.end_dts);
        }
        let (start, _) = s.edits.map(s.edits.first_media());
        let rest = s.index.end_dts - s.edits.first_media().max(s.index.dts(0));
        Some(start + rest.max(0))
    }

    /// Reads the chapter text tracks' samples into the metadata's chapters.
    fn read_chapter_tracks(&mut self) {
        let ids: Vec<u32> = self.traks.iter().flat_map(|t| t.chapters.iter().copied()).collect();
        let Some(k) = ids.iter().find_map(|id| self.st.iter().position(|s| s.id == *id)) else { return };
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
        loop {
            let Some(k) = self.next_track() else {
                if self.fragmented && self.scan_fragments()? {
                    for k in 0..self.st.len() {
                        self.tracks[k].samples = Some(self.st[k].index.n as u64);
                        self.tracks[k].duration = self.track_duration(k);
                    }
                    continue;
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
                let msg = if self.fragmented || self.cut_short {
                    "the file is cut short: reading stopped at the last whole sample"
                } else {
                    "samples placed past the end of the file were skipped"
                };
                self.warn(msg.into());
                if self.fragmented {
                    // A growing file: come back to this sample later.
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
