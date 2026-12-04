//! Ogg (Opus, Vorbis, FLAC), from RFC 3533, RFC 7845 (Opus in Ogg), the Vorbis I specification
//! and the FLAC-in-Ogg mapping.
//!
//! Pages are checked with their CRC (a damaged page is skipped and said so), packets are put
//! back together across pages, and timestamps come from the pages' granule positions: the end
//! of the last packet that finishes on a page. Opus starts at minus its pre-skip, Vorbis packet
//! lengths come from the block sizes in its headers, FLAC's from each frame's header, and a
//! last page whose granule is short of the packets' length trims the end. Seeking bisects over
//! the pages' granule positions.

use std::collections::VecDeque;

use bytes::Bytes;

use crate::demux::io::Window;
use crate::demux::{Demuxer, Metadata, SeekMode, Source};
use crate::headers;
use crate::packet::{AudioInfo, Codec, Packet, Track, TrackKind};
use crate::sniff::Format;
use crate::time::Timebase;
use crate::{Error, Result};

/// The Ogg page CRC: polynomial 0x04C11DB7, no reflection, no final xor.
const fn crc_table() -> [u32; 256] {
    let mut t = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut r = (i as u32) << 24;
        let mut k = 0;
        while k < 8 {
            r = if r & 0x8000_0000 != 0 { (r << 1) ^ 0x04C1_1DB7 } else { r << 1 };
            k += 1;
        }
        t[i] = r;
        i += 1;
    }
    t
}

static CRC: [u32; 256] = crc_table();

fn crc(data: &[u8]) -> u32 {
    let mut c = 0u32;
    for &b in data {
        c = (c << 8) ^ CRC[((c >> 24) as u8 ^ b) as usize];
    }
    c
}

/// A page, as read.
struct Page {
    /// Where it starts and ends in the file.
    pos: u64,
    end: u64,
    continued: bool,
    bos: bool,
    eos: bool,
    granule: i64,
    serial: u32,
    seq: u32,
    lacing: Vec<u8>,
    body: Vec<u8>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    Opus,
    Vorbis,
    Flac,
}

struct Stream {
    serial: u32,
    kind: Option<Kind>,
    track: usize,
    headers: Vec<Vec<u8>>,
    /// How many header packets the codec has (known after the first).
    need: usize,
    done: bool,
    selected: bool,
    partial: Vec<u8>,
    /// Dropping the start of a packet whose beginning wasn't seen (after a seek or a lost page).
    discard: bool,
    /// Where the next packet starts, in granule units; `None` until a page's granule says.
    next: Option<i64>,
    last_seq: Option<u32>,
    rate: u32,
    pre_skip: i64,
    vorbis: Option<VorbisTiming>,
    flac_block: u32,
    /// The granule of the last page seen, for the duration.
    base: Option<i64>,
}

/// Opens an Ogg file.
pub fn open(src: Box<dyn Source>) -> Result<Box<dyn Demuxer>> {
    OggDemuxer::open(src).map(|d| Box::new(d) as Box<dyn Demuxer>)
}

pub struct OggDemuxer {
    w: Window,
    streams: Vec<Stream>,
    tracks: Vec<Track>,
    out: VecDeque<Packet>,
    warnings: Vec<String>,
    meta: Metadata,
    /// Where the first audio page starts.
    data_start: u64,
    first_audio: Option<u64>,
    duration_ns: Option<i64>,
    done: bool,
    opened: bool,
}

fn invalid(s: &str) -> Error {
    Error::Invalid(s.to_string())
}

fn is_eof(e: &Error) -> bool {
    matches!(e, Error::Io(e) if e.kind() == std::io::ErrorKind::UnexpectedEof)
}

impl OggDemuxer {
    pub fn open(src: Box<dyn Source>) -> Result<OggDemuxer> {
        let mut d = OggDemuxer {
            w: Window::new(src),
            streams: vec![],
            tracks: vec![],
            out: VecDeque::new(),
            warnings: vec![],
            meta: Metadata::default(),
            data_start: 0,
            first_audio: None,
            duration_ns: None,
            done: false,
            opened: false,
        };
        d.read_headers()?;
        d.opened = true;
        if d.tracks.is_empty() {
            return Err(invalid("no Opus, Vorbis or FLAC stream in the Ogg file"));
        }
        d.duration_ns = d.tail_duration();
        Ok(d)
    }

    fn warn(&mut self, s: String) {
        if !self.warnings.contains(&s) && self.warnings.len() < 50 {
            tracing::warn!("ogg: {s}");
            self.warnings.push(s);
        }
    }

    /// The next valid page at or after the position (damaged data is skipped and said so).
    fn next_page(&mut self) -> Result<Option<Page>> {
        let mut skipped = false;
        loop {
            let start = self.w.pos();
            let head = self.w.peek(27)?.to_vec();
            if head.len() < 27 {
                return Ok(None);
            }
            if &head[..4] == b"OggS" && head[4] == 0 {
                let nsegs = head[26] as usize;
                let table = self.w.peek(27 + nsegs)?.to_vec();
                if table.len() == 27 + nsegs {
                    let body_len: usize = table[27..].iter().map(|b| *b as usize).sum();
                    let total = 27 + nsegs + body_len;
                    let remain = self.w.remaining();
                    if remain.is_none_or(|r| r >= total as u64) {
                        let all = self.w.peek(total)?;
                        if all.len() == total {
                            let mut copy = all.to_vec();
                            let want = u32::from_le_bytes([copy[22], copy[23], copy[24], copy[25]]);
                            copy[22..26].fill(0);
                            if crc(&copy) == want {
                                self.w.seek(start + total as u64);
                                if skipped {
                                    self.warn(format!("damaged data skipped before byte {start}"));
                                }
                                let flags = copy[5];
                                return Ok(Some(Page {
                                    pos: start,
                                    end: start + total as u64,
                                    continued: flags & 1 != 0,
                                    bos: flags & 2 != 0,
                                    eos: flags & 4 != 0,
                                    granule: i64::from_le_bytes(copy[6..14].try_into().expect("8 bytes")),
                                    serial: u32::from_le_bytes([copy[14], copy[15], copy[16], copy[17]]),
                                    seq: u32::from_le_bytes([copy[18], copy[19], copy[20], copy[21]]),
                                    lacing: copy[27..27 + nsegs].to_vec(),
                                    body: copy[27 + nsegs..].to_vec(),
                                }));
                            }
                        }
                    }
                }
            }
            // not a page here: find the next "OggS"
            skipped = true;
            self.w.seek(start + 1);
            let buf = self.w.peek(64 << 10)?;
            if buf.len() < 27 {
                return Ok(None);
            }
            let adv = buf.windows(4).position(|w| w == b"OggS").map(|p| p + 1).unwrap_or(buf.len() - 3);
            self.w.seek(start + adv as u64);
        }
    }

    fn read_headers(&mut self) -> Result<()> {
        let mut first = true;
        while let Some(page) = self.next_page()? {
            if first {
                if !page.bos {
                    return Err(invalid("the Ogg file doesn't start with a beginning-of-stream page"));
                }
                first = false;
            }
            let all_done = self.handle_page(page);
            // every stream has its headers, and each has given packets from one page
            if all_done
                && !self.streams.is_empty()
                && self.streams.iter().all(|s| s.kind.is_none() || (s.done && s.base.is_some()))
            {
                break;
            }
            if self.w.pos() > 64 << 20 {
                break;
            }
        }
        self.data_start = self.first_audio.unwrap_or(self.w.pos());
        Ok(())
    }

    /// Takes a page's packets. Returns whether every supported stream has its headers.
    fn handle_page(&mut self, page: Page) -> bool {
        let si = match self.streams.iter().position(|s| s.serial == page.serial) {
            Some(i) => i,
            None => {
                if !page.bos || self.opened {
                    // an unannounced stream or a chained one
                    if page.bos {
                        self.warn("a chained stream was not read".into());
                    }
                    return self.streams.iter().all(|s| s.kind.is_none() || s.done);
                }
                self.streams.push(Stream {
                    serial: page.serial,
                    kind: None,
                    track: 0,
                    headers: vec![],
                    need: 0,
                    done: false,
                    selected: true,
                    partial: vec![],
                    discard: false,
                    next: None,
                    last_seq: None,
                    rate: 48000,
                    pre_skip: 0,
                    vorbis: None,
                    flac_block: 0,
                    base: None,
                });
                self.streams.len() - 1
            }
        };
        if let Some(prev) = self.streams[si].last_seq
            && page.seq != prev.wrapping_add(1)
            && self.streams[si].kind.is_some()
        {
            self.streams[si].partial.clear();
            self.streams[si].discard = true;
            self.streams[si].next = None;
            self.warn("pages are missing in the Ogg file".into());
        }
        self.streams[si].last_seq = Some(page.seq);

        let packets = split_packets(&mut self.streams[si], &page);
        let mut audio: Vec<Vec<u8>> = vec![];
        for p in packets {
            if self.streams[si].done {
                audio.push(p);
                continue;
            }
            if self.streams[si].headers.is_empty() && self.streams[si].kind.is_none() && page.bos {
                self.identify(si, &p);
            }
            if self.streams[si].kind.is_none() {
                continue;
            }
            self.streams[si].headers.push(p);
            if self.streams[si].headers.len() >= self.streams[si].need {
                self.finish_stream(si);
            }
        }
        if !audio.is_empty() && self.streams[si].kind.is_some() {
            if self.first_audio.is_none() {
                self.first_audio = Some(page.pos);
            }
            self.audio_packets(si, audio, &page);
        }
        self.streams.iter().all(|s| s.kind.is_none() || s.done)
    }

    /// What codec a stream's first packet says, and a track for it.
    fn identify(&mut self, si: usize, p: &[u8]) {
        let (kind, need) = if p.starts_with(b"OpusHead") {
            (Kind::Opus, 2)
        } else if p.len() >= 7 && p[0] == 1 && &p[1..7] == b"vorbis" {
            (Kind::Vorbis, 3)
        } else if p.len() >= 13 && p[0] == 0x7F && &p[1..5] == b"FLAC" {
            (Kind::Flac, 1 + u16::from_be_bytes([p[7], p[8]]) as usize)
        } else {
            let name: String = p.iter().take(8).filter(|b| b.is_ascii_graphic()).map(|b| *b as char).collect();
            self.warn(format!("an Ogg stream of another kind ({name}) was not read"));
            return;
        };
        let s = &mut self.streams[si];
        s.kind = Some(kind);
        s.need = need.max(1);
        s.track = self.tracks.len();
        self.tracks.push(Track {
            index: s.track,
            id: s.serial as u64,
            kind: TrackKind::Audio,
            codec: match kind {
                Kind::Opus => Codec::Opus,
                Kind::Vorbis => Codec::Vorbis,
                Kind::Flac => Codec::Flac,
            },
            config: Bytes::new(),
            alpha_config: None,
            timebase: Timebase::per_second(48000),
            duration: None,
            samples: None,
            video: None,
            audio: None,
            language: None,
            title: None,
            default: self.tracks.is_empty(),
        });
    }

    /// All headers are in: the track's configuration, rate and metadata.
    fn finish_stream(&mut self, si: usize) {
        let kind = self.streams[si].kind.expect("identified");
        let heads = self.streams[si].headers.clone();
        let mut channels = 2u16;
        let mut rate = 48000u32;
        let mut bits = 0u16;
        let mut frame_samples = 0u32;
        let mut priming = 0u32;
        let mut config: Vec<u8> = vec![];
        let mut comments: Option<Vec<u8>> = None;
        match kind {
            Kind::Opus => {
                config = heads[0].clone();
                if let Some(h) = headers::opus::parse_opus_head(&heads[0]) {
                    channels = h.channels as u16;
                    priming = h.pre_skip as u32;
                    self.streams[si].pre_skip = h.pre_skip as i64;
                }
                if let Some(h) = heads.get(1)
                    && h.starts_with(b"OpusTags")
                {
                    comments = Some(h[8..].to_vec());
                }
            }
            Kind::Vorbis => {
                if heads.len() >= 3 {
                    if let Some(t) = VorbisTiming::from_headers(&heads[0], &heads[2]) {
                        channels = t.channels as u16;
                        rate = t.rate;
                        self.streams[si].vorbis = Some(t);
                    }
                    config = xiph_lace(&[&heads[0], &heads[1], &heads[2]]);
                    comments = heads[1].get(7..).map(|c| c.to_vec());
                }
            }
            Kind::Flac => {
                // the first packet: 0x7F "FLAC", version, header count, then "fLaC" and STREAMINFO
                let first = &heads[0];
                if let Some(rest) = first.get(9..)
                    && rest.starts_with(b"fLaC")
                    && rest.len() >= 4 + 4 + 34
                {
                    let mut c = rest[..4 + 4 + 34].to_vec();
                    c[4] |= 0x80;
                    if let Some(info) = headers::flac::find_streaminfo(&c) {
                        channels = info.channels as u16;
                        rate = info.rate;
                        bits = info.bits as u16;
                        if info.min_block == info.max_block {
                            frame_samples = info.max_block as u32;
                        }
                    }
                    config = c;
                }
                for h in heads.iter().skip(1) {
                    if h.len() >= 4 && h[0] & 0x7F == 4 {
                        comments = Some(h[4..].to_vec());
                    }
                }
                self.streams[si].flac_block = frame_samples;
            }
        }
        if rate == 0 {
            rate = 48000;
        }
        let s = &mut self.streams[si];
        s.rate = rate;
        s.done = true;
        let t = &mut self.tracks[s.track];
        t.config = Bytes::from(config);
        t.timebase = Timebase::per_second(rate);
        t.audio = Some(AudioInfo { rate, channels, bits, frame_samples, priming });
        if let Some(c) = comments {
            self.read_comments(&c);
        }
    }

    fn read_comments(&mut self, c: &[u8]) {
        let rd = |p: &mut usize| -> Option<usize> {
            let v = u32::from_le_bytes(c.get(*p..*p + 4)?.try_into().ok()?) as usize;
            *p += 4;
            Some(v)
        };
        let mut p = 0;
        let Some(vendor) = rd(&mut p) else { return };
        let Some(v) = c.get(p..p.saturating_add(vendor)) else { return };
        let vendor = String::from_utf8_lossy(v).into_owned();
        p += vendor.len().max(v.len());
        let Some(n) = rd(&mut p) else { return };
        let mut chapters: Vec<(i64, String)> = vec![];
        let mut chapter_names: Vec<(String, String)> = vec![];
        for _ in 0..n.min(10_000) {
            let Some(l) = rd(&mut p) else { break };
            let Some(e) = c.get(p..p.saturating_add(l)) else { break };
            p += l;
            let text = String::from_utf8_lossy(e);
            let Some((k, val)) = text.split_once('=') else { continue };
            let key = k.to_ascii_uppercase();
            match key.as_str() {
                "TITLE" if self.meta.title.is_none() => self.meta.title = Some(val.to_string()),
                "ARTIST" if self.meta.artist.is_none() => self.meta.artist = Some(val.to_string()),
                "ENCODER" if self.meta.encoder.is_none() => self.meta.encoder = Some(val.to_string()),
                "DATE" if self.meta.created.is_none() => self.meta.created = Some(val.to_string()),
                _ => {
                    if let Some(num) = key.strip_prefix("CHAPTER") {
                        if let Some(id) = num.strip_suffix("NAME") {
                            chapter_names.push((id.to_string(), val.to_string()));
                        } else if let Some(ns) = parse_chapter_time(val) {
                            chapters.push((ns, num.to_string()));
                        }
                    }
                }
            }
        }
        if self.meta.encoder.is_none() && !vendor.is_empty() {
            self.meta.encoder = Some(vendor);
        }
        for (ns, id) in chapters {
            let name = chapter_names.iter().find(|(i, _)| *i == id).map(|(_, n)| n.clone()).unwrap_or_default();
            self.meta.chapters.push((ns, name));
        }
        self.meta.chapters.sort_by_key(|c| c.0);
    }

    /// Audio packets of a page: their lengths and timestamps from the granule position.
    fn audio_packets(&mut self, si: usize, packets: Vec<Vec<u8>>, page: &Page) {
        let kind = self.streams[si].kind.expect("identified");
        let mut durs: Vec<i64> = Vec::with_capacity(packets.len());
        for p in &packets {
            let d = match kind {
                Kind::Opus => opus_packet_samples(p).unwrap_or(0) as i64,
                Kind::Vorbis => self.streams[si].vorbis.as_mut().map(|v| v.packet_samples(p)).unwrap_or(0) as i64,
                Kind::Flac => {
                    let fixed = self.streams[si].flac_block;
                    flac_frame_samples(p).or((fixed > 0).then_some(fixed)).unwrap_or(0) as i64
                }
            };
            durs.push(d);
        }
        let total: i64 = durs.iter().sum();
        let granule = page.granule;
        let st = &mut self.streams[si];
        let mut start = match st.next {
            Some(n) => n,
            None => {
                // first page since the start or a seek: the granule is where the last packet ends
                if granule >= 0 && granule >= total { granule - total } else { 0 }
            }
        };
        if granule >= 0 && st.next.is_some() {
            let expect = start.saturating_add(total);
            if granule > expect {
                // pages lost: believe the granule
                start = granule - total;
            } else if granule < expect && page.eos {
                // the last packet is cut short (the end trimmed)
                let mut cut = expect.saturating_sub(granule);
                for d in durs.iter_mut().rev() {
                    let take = cut.min(*d);
                    *d -= take;
                    cut -= take;
                    if cut == 0 {
                        break;
                    }
                }
            }
        }
        if st.base.is_none() {
            st.base = Some(start);
        }
        let track = st.track;
        let selected = st.selected;
        let pre = st.pre_skip;
        let mut at = start;
        for (p, d) in packets.into_iter().zip(durs) {
            if selected && !p.is_empty() {
                let pts = at.saturating_sub(pre);
                self.out.push_back(Packet {
                    track,
                    pts,
                    dts: pts,
                    duration: d,
                    keyframe: true,
                    data: Bytes::from(p),
                    alpha: None,
                });
            }
            at = at.saturating_add(d);
        }
        self.streams[si].next = Some(at);
    }

    /// The length from the last pages' granule positions.
    fn tail_duration(&mut self) -> Option<i64> {
        let len = self.w.len()?;
        let save = self.w.pos();
        let from = len.saturating_sub(256 << 10);
        self.w.seek(from);
        let mut last: Vec<(u32, i64)> = vec![];
        while let Ok(Some(p)) = self.next_page() {
            if p.granule >= 0 {
                match last.iter_mut().find(|(s, _)| *s == p.serial) {
                    Some(e) => e.1 = p.granule,
                    None => last.push((p.serial, p.granule)),
                }
            }
        }
        self.w.seek(save);
        let mut best = 0i64;
        for s in &self.streams {
            if s.kind.is_none() {
                continue;
            }
            let Some((_, g)) = last.iter().find(|(ser, _)| *ser == s.serial) else { continue };
            let base = s.base.unwrap_or(0);
            let samples = g.saturating_sub(base).saturating_sub(s.pre_skip).max(0);
            let t = &mut self.tracks[s.track];
            t.duration = Some(samples);
            best = best.max(Timebase::per_second(s.rate).to_ns(samples));
        }
        (best > 0).then_some(best)
    }

    /// Reads pages until a packet is queued; false at the end.
    fn fill(&mut self) -> Result<bool> {
        while self.out.is_empty() {
            let page = match self.next_page() {
                Ok(Some(p)) => p,
                Ok(None) => return Ok(false),
                Err(e) if is_eof(&e) => return Ok(false),
                Err(e) => return Err(e),
            };
            self.handle_page(page);
        }
        Ok(true)
    }

    /// The first valid page of stream `serial` at or after `pos` whose granule is known.
    fn page_at_or_after(&mut self, pos: u64, serial: u32, limit: u64) -> Result<Option<Page>> {
        self.w.seek(pos);
        loop {
            let Some(p) = self.next_page()? else { return Ok(None) };
            if p.pos >= limit {
                return Ok(None);
            }
            if p.serial == serial && p.granule >= 0 {
                return Ok(Some(p));
            }
        }
    }
}

/// A page's packets, put together with what continued from the page before.
fn split_packets(st: &mut Stream, page: &Page) -> Vec<Vec<u8>> {
    let mut out = vec![];
    let mut off = 0usize;
    let mut cur: Vec<u8> = Vec::new();
    let mut dropping = false;
    if page.continued {
        if st.partial.is_empty() || st.discard {
            // the start of this packet was never seen
            dropping = true;
        } else {
            cur = std::mem::take(&mut st.partial);
        }
    } else {
        st.partial.clear();
    }
    st.discard = false;
    for &lace in &page.lacing {
        let n = lace as usize;
        let Some(chunk) = page.body.get(off..off + n) else { break };
        off += n;
        if !dropping {
            cur.extend_from_slice(chunk);
        }
        if lace < 255 {
            if dropping {
                dropping = false;
            } else {
                out.push(std::mem::take(&mut cur));
            }
        }
    }
    if !dropping {
        st.partial = cur;
    } else {
        st.partial.clear();
        st.discard = true;
    }
    out
}

fn parse_chapter_time(s: &str) -> Option<i64> {
    let mut parts = s.split(':');
    let h: i64 = parts.next()?.trim().parse().ok()?;
    let m: i64 = parts.next()?.trim().parse().ok()?;
    let sec = parts.next()?.trim();
    let (s_whole, frac) = sec.split_once('.').unwrap_or((sec, "0"));
    let s_i: i64 = s_whole.parse().ok()?;
    let mut ms = frac.chars().take(3).collect::<String>();
    while ms.len() < 3 {
        ms.push('0');
    }
    let ms: i64 = ms.parse().ok()?;
    Some(((h * 60 + m) * 60 + s_i) * 1_000_000_000 + ms * 1_000_000)
}

impl Demuxer for OggDemuxer {
    fn format(&self) -> Format {
        Format::Ogg
    }

    fn tracks(&self) -> &[Track] {
        &self.tracks
    }

    fn duration_ns(&self) -> Option<i64> {
        self.duration_ns
    }

    fn select(&mut self, tracks: &[usize]) {
        for s in &mut self.streams {
            if s.kind.is_some() {
                s.selected = tracks.contains(&s.track);
            }
        }
        self.out.retain(|p| tracks.contains(&p.track));
    }

    fn read(&mut self) -> Result<Option<Packet>> {
        if self.out.is_empty() && !self.done && !self.fill()? {
            self.done = true;
        }
        Ok(self.out.pop_front())
    }

    fn seek(&mut self, track: usize, ts: i64, mode: SeekMode) -> Result<i64> {
        let st = self
            .streams
            .iter()
            .find(|s| s.kind.is_some() && s.track == track)
            .ok_or_else(|| invalid("no such track"))?;
        let serial = st.serial;
        let rate = st.rate as i64;
        let pre = st.pre_skip;
        let kind = st.kind.expect("track");
        // decoding starts a little early: Opus needs 80 ms of pre-roll
        let roll = if kind == Kind::Opus { rate * 80 / 1000 } else { 0 };
        let base = st.base.unwrap_or(0);
        let target = ts.saturating_add(pre).saturating_sub(roll);
        let len = self.w.len();

        // the last page of the stream whose granule is below the target
        let mut best: Option<u64> = None; // where reading starts: the end of that page
        let mut lo = self.data_start;
        if let Some(len) = len
            && target > base
        {
            let mut hi = len;
            while hi.saturating_sub(lo) > 64 << 10 {
                let mid = lo + (hi - lo) / 2;
                match self.page_at_or_after(mid, serial, hi) {
                    Ok(Some(p)) if p.granule < target => {
                        best = Some(p.end);
                        lo = p.end;
                    }
                    Ok(_) => hi = mid,
                    Err(e) if is_eof(&e) => hi = mid,
                    Err(e) => return Err(e),
                }
            }
            // refine by reading forward
            self.w.seek(lo);
            while let Ok(Some(p)) = self.next_page() {
                if p.serial == serial && p.granule >= 0 {
                    if p.granule < target {
                        best = Some(p.end);
                    } else {
                        break;
                    }
                }
            }
        } else if len.is_none() && target > base {
            // no length: read from the start
            self.w.seek(self.data_start);
            while let Ok(Some(p)) = self.next_page() {
                if p.serial == serial && p.granule >= 0 {
                    if p.granule < target {
                        best = Some(p.end);
                    } else {
                        break;
                    }
                }
            }
        }
        self.out.clear();
        self.done = false;
        for s in &mut self.streams {
            s.partial.clear();
            s.next = None;
            s.last_seq = None;
            s.discard = true;
            if let Some(v) = s.vorbis.as_mut() {
                v.reset();
            }
        }
        self.w.seek(best.unwrap_or(self.data_start));
        // the first packet read says where we landed
        loop {
            if !self.fill()? {
                self.done = true;
                return Err(invalid("nothing to read after the seek point"));
            }
            match mode {
                SeekMode::SyncBefore => {
                    // start at the last packet that begins at or before the target (less the
                    // pre-roll): the page the search chose holds it
                    let from = ts.saturating_sub(roll);
                    while self.out.len() >= 2 && self.out[1].track == track && self.out[1].pts <= from {
                        self.out.pop_front();
                    }
                    return Ok(self.out.front().map(|p| p.pts).unwrap_or(ts));
                }
                SeekMode::SyncAfter => {
                    while let Some(p) = self.out.front() {
                        if p.track == track && p.pts >= ts {
                            return Ok(p.pts);
                        }
                        self.out.pop_front();
                    }
                }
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

/// Xiph lacing as Matroska's `CodecPrivate` for Vorbis: the packet count minus one, the sizes
/// of all but the last, then the packets.
pub(crate) fn xiph_lace(packets: &[&[u8]]) -> Vec<u8> {
    let mut out = vec![(packets.len() - 1) as u8];
    for p in &packets[..packets.len() - 1] {
        let mut n = p.len();
        while n >= 255 {
            out.push(255);
            n -= 255;
        }
        out.push(n as u8);
    }
    for p in packets {
        out.extend_from_slice(p);
    }
    out
}

/// The packets of a Xiph-laced block.
pub(crate) fn xiph_unlace(d: &[u8]) -> Option<Vec<&[u8]>> {
    let count = *d.first()? as usize + 1;
    let mut sizes = Vec::with_capacity(count);
    let mut p = 1;
    for _ in 0..count - 1 {
        let mut n = 0usize;
        loop {
            let b = *d.get(p)?;
            p += 1;
            n = n.checked_add(b as usize)?;
            if b != 255 {
                break;
            }
        }
        sizes.push(n);
    }
    let mut out = vec![];
    for n in sizes {
        out.push(d.get(p..p.checked_add(n)?)?);
        p += n;
    }
    out.push(d.get(p..)?);
    Some(out)
}

/// Samples (at 48 kHz) in an Opus packet, from its table-of-contents byte (RFC 6716 §3.1).
pub(crate) fn opus_packet_samples(pkt: &[u8]) -> Option<u32> {
    let toc = *pkt.first()?;
    let config = toc >> 3;
    let size = match config {
        0..=11 => [480, 960, 1920, 2880][(config % 4) as usize],
        12..=15 => [480, 960][(config % 2) as usize],
        _ => [120, 240, 480, 960][(config % 4) as usize],
    };
    let frames = match toc & 3 {
        0 => 1,
        1 | 2 => 2,
        _ => (*pkt.get(1)? & 0x3F) as u32,
    };
    Some(size * frames)
}

/// Samples in a FLAC frame, from its header (RFC 9639 §9.1).
pub(crate) fn flac_frame_samples(pkt: &[u8]) -> Option<u32> {
    if pkt.len() < 5 || pkt[0] != 0xFF || pkt[1] & 0xFC != 0xF8 {
        return None;
    }
    let code = pkt[2] >> 4;
    // the coded frame or sample number follows the 4-byte header
    let lead = pkt[4];
    let num_len = match lead.leading_ones() {
        0 => 1,
        n @ 2..=7 => n as usize,
        _ => return None,
    };
    let at = 4 + num_len;
    Some(match code {
        1 => 192,
        2..=5 => 576 << (code - 2),
        6 => *pkt.get(at)? as u32 + 1,
        7 => u16::from_be_bytes([*pkt.get(at)?, *pkt.get(at + 1)?]) as u32 + 1,
        8..=15 => 256 << (code - 8),
        _ => return None,
    })
}

/// Vorbis block sizes and modes, enough to know how long each packet is (Vorbis I §4.2, §7).
pub(crate) struct VorbisTiming {
    pub channels: u8,
    pub rate: u32,
    blocks: [u32; 2],
    modes: Vec<bool>,
    mode_bits: u32,
    prev: Option<u32>,
}

/// LSB-first bits.
struct LsbBits<'a> {
    d: &'a [u8],
    pos: usize,
}

impl LsbBits<'_> {
    fn u(&mut self, n: u32) -> Option<u32> {
        let mut v = 0u64;
        for i in 0..n {
            let byte = *self.d.get(self.pos >> 3)?;
            v |= (((byte >> (self.pos & 7)) & 1) as u64) << i;
            self.pos += 1;
        }
        Some(v as u32)
    }

    fn skip(&mut self, n: u64) -> Option<()> {
        self.pos = self.pos.checked_add(usize::try_from(n).ok()?)?;
        (self.pos <= self.d.len() * 8).then_some(())
    }
}

fn ilog(x: u32) -> u32 {
    32 - x.leading_zeros()
}

impl VorbisTiming {
    /// From the identification and setup headers.
    pub fn from_headers(ident: &[u8], setup: &[u8]) -> Option<VorbisTiming> {
        if ident.len() < 30 || ident[0] != 1 || &ident[1..7] != b"vorbis" {
            return None;
        }
        let channels = ident[11];
        let rate = u32::from_le_bytes(ident[12..16].try_into().ok()?);
        let b0 = 1u32 << (ident[28] & 15);
        let b1 = 1u32 << (ident[28] >> 4);
        if channels == 0 || !(64..=8192).contains(&b0) || !(64..=8192).contains(&b1) || b0 > b1 {
            return None;
        }
        let modes = parse_vorbis_setup(setup, channels)?;
        let mode_bits = ilog(modes.len() as u32 - 1);
        Some(VorbisTiming { channels, rate, blocks: [b0, b1], modes, mode_bits, prev: None })
    }

    pub fn reset(&mut self) {
        self.prev = None;
    }

    /// Samples this packet adds to the output (none for the first after a start or seek, and
    /// for a header or empty packet).
    pub fn packet_samples(&mut self, pkt: &[u8]) -> u32 {
        let Some(&b0) = pkt.first() else { return 0 };
        if b0 & 1 != 0 {
            return 0;
        }
        let mode = ((b0 >> 1) as u32) & ((1u32 << self.mode_bits) - 1);
        let mode = if self.mode_bits > 7 {
            let mut b = LsbBits { d: pkt, pos: 1 };
            b.u(self.mode_bits).unwrap_or(0)
        } else {
            mode
        };
        let long = self.modes.get(mode as usize).copied().unwrap_or(false);
        let cur = self.blocks[long as usize];
        let n = match self.prev {
            Some(p) => p / 4 + cur / 4,
            None => 0,
        };
        self.prev = Some(cur);
        n
    }
}

/// The modes' block flags from a Vorbis setup header: everything before them is read and
/// dropped (codebooks, floors, residues, mappings).
fn parse_vorbis_setup(d: &[u8], channels: u8) -> Option<Vec<bool>> {
    if d.len() < 8 || d[0] != 5 || &d[1..7] != b"vorbis" {
        return None;
    }
    let mut b = LsbBits { d: &d[7..], pos: 0 };
    let books = b.u(8)? + 1;
    for _ in 0..books {
        if b.u(24)? != 0x564342 {
            return None;
        }
        let dim = b.u(16)? as u64;
        let entries = b.u(24)?;
        if b.u(1)? == 0 {
            let sparse = b.u(1)?;
            for _ in 0..entries {
                if sparse == 1 {
                    if b.u(1)? == 1 {
                        b.u(5)?;
                    }
                } else {
                    b.u(5)?;
                }
            }
        } else {
            b.u(5)?;
            let mut i = 0u32;
            while i < entries {
                let n = b.u(ilog(entries - i))?;
                if n == 0 {
                    return None;
                }
                i = i.checked_add(n)?;
            }
        }
        let lookup = b.u(4)?;
        match lookup {
            0 => {}
            1 | 2 => {
                b.u(32)?;
                b.u(32)?;
                let value_bits = b.u(4)? as u64 + 1;
                b.u(1)?;
                let values = if lookup == 1 {
                    if dim == 0 {
                        return None;
                    }
                    // the largest r with r^dim <= entries
                    let pow = |r: u64| -> u128 {
                        let mut p = 1u128;
                        for _ in 0..dim {
                            p = p.saturating_mul(r as u128);
                            if p > u64::MAX as u128 {
                                break;
                            }
                        }
                        p
                    };
                    let mut r = (entries as f64).powf(1.0 / dim as f64).floor() as u64;
                    while r > 0 && pow(r) > entries as u128 {
                        r -= 1;
                    }
                    while pow(r + 1) <= entries as u128 {
                        r += 1;
                    }
                    r
                } else {
                    entries as u64 * dim
                };
                b.skip(values.checked_mul(value_bits)?)?;
            }
            _ => return None,
        }
    }
    let times = b.u(6)? + 1;
    for _ in 0..times {
        b.u(16)?;
    }
    let floors = b.u(6)? + 1;
    for _ in 0..floors {
        match b.u(16)? {
            0 => {
                b.skip(8 + 16 + 16 + 6 + 8)?;
                let n = b.u(4)? + 1;
                b.skip(n as u64 * 8)?;
            }
            1 => {
                let partitions = b.u(5)?;
                let mut classes = Vec::with_capacity(partitions as usize);
                let mut max = 0;
                for _ in 0..partitions {
                    let c = b.u(4)?;
                    max = max.max(c);
                    classes.push(c);
                }
                let mut dims = vec![0u32; max as usize + 1];
                for dim in dims.iter_mut() {
                    *dim = b.u(3)? + 1;
                    let sub = b.u(2)?;
                    if sub != 0 {
                        b.u(8)?;
                    }
                    b.skip((1u64 << sub) * 8)?;
                }
                b.u(2)?;
                let range_bits = b.u(4)?;
                for c in classes {
                    b.skip(dims[c as usize] as u64 * range_bits as u64)?;
                }
            }
            _ => return None,
        }
    }
    let residues = b.u(6)? + 1;
    for _ in 0..residues {
        if b.u(16)? > 2 {
            return None;
        }
        b.skip(24 + 24 + 24)?;
        let classes = b.u(6)? + 1;
        b.u(8)?;
        let mut books_used = 0u64;
        for _ in 0..classes {
            let low = b.u(3)?;
            let flag = b.u(1)?;
            let high = if flag == 1 { b.u(5)? } else { 0 };
            books_used += (low | (high << 3)).count_ones() as u64;
        }
        b.skip(books_used * 8)?;
    }
    let mappings = b.u(6)? + 1;
    let ch_bits = ilog((channels as u32).saturating_sub(1));
    for _ in 0..mappings {
        if b.u(16)? != 0 {
            return None;
        }
        let submaps = if b.u(1)? == 1 { b.u(4)? + 1 } else { 1 };
        if b.u(1)? == 1 {
            let steps = b.u(8)? + 1;
            for _ in 0..steps {
                b.u(ch_bits)?;
                b.u(ch_bits)?;
            }
        }
        b.u(2)?;
        if submaps > 1 {
            b.skip(channels as u64 * 4)?;
        }
        b.skip(submaps as u64 * 24)?;
    }
    let modes = b.u(6)? + 1;
    let mut out = Vec::with_capacity(modes as usize);
    for _ in 0..modes {
        out.push(b.u(1)? == 1);
        b.skip(16 + 16 + 8)?;
    }
    Some(out)
}
