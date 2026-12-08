//! MPEG transport streams, from ISO/IEC 13818-1: 188-byte packets (and 192-byte M2TS and
//! 204-byte ones), PAT and PMT, PES reassembly, 33-bit timestamps unwrapped across the wrap,
//! timeline jumps carried on, continuity errors counted as damage.
//!
//! H.264 and HEVC come out as length-prefixed NAL units with an `avcC` or `hvcC` record built
//! from the parameter sets found in the stream, the same layout MP4 gives decoders; AAC in ADTS
//! comes out as raw frames with its AudioSpecificConfig built from the header. Seeking
//! interpolates over the file by byte position and reads forward to a keyframe.

use std::collections::{HashMap, VecDeque};

use bytes::Bytes;

use crate::demux::conf::{self, annexb_nals, build_asc, build_avcc, build_hvcc};
use crate::demux::io::Window;
use crate::demux::{Demuxer, Metadata, SeekMode, Source};
use crate::headers;
use crate::packet::{AudioInfo, Codec, Colour, Packet, Rotation, Track, TrackKind, VideoInfo};
use crate::sniff::Format;
use crate::time::{Rational, Timebase};
use crate::{Error, Result};

const WRAP: i64 = 1 << 33;
/// A timestamp this far from the last is a jump in the timeline, not a continuation.
const JUMP: i64 = 10 * 90_000;
const SCAN_LIMIT: u64 = 16 << 20;
const MAX_PES: usize = 64 << 20;

fn invalid(s: impl Into<String>) -> Error {
    Error::Invalid(s.into())
}

fn is_eof(e: &Error) -> bool {
    matches!(e, Error::Io(e) if e.kind() == std::io::ErrorKind::UnexpectedEof)
}

/// Opens a transport stream, timestamps from the first sample shown.
pub fn open(src: Box<dyn Source>) -> Result<Box<dyn Demuxer>> {
    TsDemuxer::open(src, true).map(|d| Box::new(d) as Box<dyn Demuxer>)
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    H264,
    Hevc,
    Mpeg2,
    Aac,
    Mpeg1Audio,
    Ac3,
    Eac3,
    Opus,
    Other,
}

struct Es {
    pid: u16,
    kind: Kind,
    track: usize,
    // PES in progress
    buf: Vec<u8>,
    started: bool,
    want: Option<usize>,
    start_pos: u64,
    rai: bool,
    last_cc: Option<u8>,
    // what's been learned
    sps: Vec<Vec<u8>>,
    pps: Vec<Vec<u8>>,
    vps: Vec<Vec<u8>>,
    ready: bool,
    need_key: bool,
    selected: bool,
    /// Where the next audio frame starts when its PES has no timestamp.
    next_pts: Option<i64>,
    held: Option<(Packet, u64)>,
    last_dur: i64,
    first_ts: Option<i64>,
    deltas: Vec<i64>,
    opus_channels: u8,
    /// MPEG-2: 90 kHz ticks a picture lasts (the sequence header's frame rate).
    mpeg2_frame: Option<f64>,
    /// MPEG-2: the presentation time of temporal reference 0 in the current GOP.
    mpeg2_base: Option<i64>,
    /// MPEG-2: the last picture's decode time.
    mpeg2_last_dts: Option<i64>,
}

struct Queued {
    p: Packet,
    pos: u64,
}

pub struct TsDemuxer {
    w: Window,
    psize: usize,
    lead: usize,
    /// Where the first packet starts.
    first_pos: u64,
    streams: Vec<Es>,
    by_pid: HashMap<u16, usize>,
    tracks: Vec<Track>,
    pmt_pid: Option<u16>,
    program: Option<u16>,
    section: HashMap<u16, Vec<u8>>,
    pat_cc: Option<u8>,
    pmt_cc: Option<u8>,
    queue: VecDeque<Queued>,
    warnings: Vec<String>,
    normalize: bool,
    /// Subtracted from every timestamp.
    origin: i64,
    last_ts: Option<i64>,
    /// Added to every unwrapped timestamp: the timeline's continuation after a jump.
    shift: i64,
    jump_pending: bool,
    max_out: i64,
    duration_ticks: Option<i64>,
    eof: bool,
    flushed: bool,
    tei_warned: bool,
    scrambled: bool,
}

/// The MPEG CRC-32 (polynomial 0x04C11DB7, initial value all ones, no reflection).
fn crc32(data: &[u8]) -> u32 {
    let mut c = 0xFFFF_FFFFu32;
    for &b in data {
        c ^= (b as u32) << 24;
        for _ in 0..8 {
            c = if c & 0x8000_0000 != 0 { (c << 1) ^ 0x04C1_1DB7 } else { c << 1 };
        }
    }
    c
}

fn timestamp(b: &[u8]) -> i64 {
    ((((b[0] as i64) >> 1) & 0x07) << 30)
        | ((b[1] as i64) << 22)
        | ((((b[2] as i64) >> 1) & 0x7F) << 15)
        | ((b[3] as i64) << 7)
        | ((b[4] as i64) >> 1)
}

/// What a PES says: (header end, pts, dts) of the packet in `pes`.
fn pes_header(pes: &[u8]) -> Option<(usize, Option<i64>, Option<i64>)> {
    if pes.len() < 9 || pes[0] != 0 || pes[1] != 0 || pes[2] != 1 {
        return None;
    }
    let sid = pes[3];
    // streams without the optional header
    if matches!(sid, 0xBC | 0xBE | 0xBF | 0xF0 | 0xF1 | 0xF2 | 0xF8 | 0xFF) {
        return None;
    }
    let flags = pes[7] >> 6;
    let end = 9 + pes[8] as usize;
    if pes.len() < end {
        return None;
    }
    let pts = (flags & 2 != 0 && pes.len() >= 14).then(|| timestamp(&pes[9..14]));
    let dts = (flags == 3 && pes.len() >= 19).then(|| timestamp(&pes[14..19]));
    Some((end, pts, dts))
}

impl TsDemuxer {
    /// Opens a transport stream. With `normalize`, timestamps start at the first sample
    /// shown; without, they're the stream's own (unwrapped), for callers joining streams.
    pub fn open(src: Box<dyn Source>, normalize: bool) -> Result<TsDemuxer> {
        let mut w = Window::new(src);
        let (psize, lead, first_pos) = detect_layout(&mut w)?;
        let mut d = TsDemuxer {
            w,
            psize,
            lead,
            first_pos,
            streams: vec![],
            by_pid: HashMap::new(),
            tracks: vec![],
            pmt_pid: None,
            program: None,
            section: HashMap::new(),
            pat_cc: None,
            pmt_cc: None,
            queue: VecDeque::new(),
            warnings: vec![],
            normalize,
            origin: 0,
            last_ts: None,
            shift: 0,
            jump_pending: false,
            max_out: 0,
            duration_ticks: None,
            eof: false,
            flushed: false,
            tei_warned: false,
            scrambled: false,
        };
        d.w.seek(first_pos);
        d.scan_headers()?;
        if d.tracks.is_empty() {
            return Err(invalid("no audio or video stream in the transport stream"));
        }
        d.finish_open();
        Ok(d)
    }

    fn warn(&mut self, s: impl Into<String>) {
        let s = s.into();
        if !self.warnings.contains(&s) && self.warnings.len() < 50 {
            tracing::warn!("mpeg-ts: {s}");
            self.warnings.push(s);
        }
    }

    /// Reads until the streams are known and each has what a decoder needs, or the scan limit.
    fn scan_headers(&mut self) -> Result<()> {
        loop {
            if self.w.pos() - self.first_pos > SCAN_LIMIT {
                break;
            }
            let more = self.pump()?;
            if !more {
                break;
            }
            if !self.streams.is_empty() && self.streams.iter().all(|s| s.ready) {
                break;
            }
        }
        Ok(())
    }

    fn finish_open(&mut self) {
        // the first timestamp of each stream; the earliest is time zero
        let first = self.streams.iter().filter_map(|s| s.first_ts).min();
        if self.normalize {
            self.origin = first.unwrap_or(0);
        }
        self.eof = false;
        // frame rates from the decode times of what's been read
        for i in 0..self.streams.len() {
            let s = &self.streams[i];
            if self.tracks[s.track].kind != TrackKind::Video || s.deltas.len() < 2 {
                continue;
            }
            let mut d = s.deltas.clone();
            d.sort_unstable();
            let med = d[d.len() / 2];
            if med > 0 {
                let ti = s.track;
                if let Some(v) = self.tracks[ti].video.as_mut() {
                    v.frame_rate = Some(headers::reduce(90_000, med as u64));
                }
            }
        }
        let origin = self.origin;
        self.duration_ticks = self.tail_duration(origin);
        if let Some(d) = self.duration_ticks {
            for t in &mut self.tracks {
                t.duration = Some(d);
            }
        }
        // a seek of the packet queue back to the start of the stream is not needed: what was read
        // stays queued
    }

    /// Where the file ends, from the origin: the latest end among its streams in the final
    /// stretch of the file. A video stream ends a frame after its latest time; a sound stream
    /// where its last PES's frames end, since a PES often carries several (a time only for the
    /// first), and the sound may run on past the pictures.
    fn tail_duration(&mut self, origin: i64) -> Option<i64> {
        let len = self.w.len()?;
        let saved = self.w.pos();
        let span = 4u64 << 20;
        let from = len.saturating_sub(span).max(self.first_pos);
        let from = self.align(from);
        let first_abs = self.streams.iter().filter_map(|s| s.first_ts).min()?;
        // per stream: the latest time, and the last PES (its time and what's been read of it)
        let mut latest: Vec<Option<i64>> = vec![None; self.streams.len()];
        let mut last: Vec<Option<(i64, Vec<u8>)>> = vec![None; self.streams.len()];
        self.w.seek(from);
        while self.w.pos() + self.psize as u64 <= len {
            let Some((_, pkt)) = self.next_raw().ok().flatten() else { break };
            let pid = (((pkt[1] & 0x1F) as u16) << 8) | pkt[2] as u16;
            let Some(si) = self.streams.iter().position(|s| s.pid == pid) else { continue };
            let afc = (pkt[3] >> 4) & 3;
            if afc & 1 == 0 {
                continue;
            }
            let at = if afc & 2 != 0 { 5 + pkt[4] as usize } else { 4 };
            if at >= 188 {
                continue;
            }
            let audio = self.tracks[self.streams[si].track].kind == TrackKind::Audio;
            if pkt[1] & 0x40 != 0 {
                let Some((hl, Some(p), _)) = pes_header(&pkt[at..]) else {
                    last[si] = None;
                    continue;
                };
                let v = unwrap_near_start(p, first_abs);
                latest[si] = Some(latest[si].map_or(v, |b| b.max(v)));
                if audio {
                    last[si] = Some((v, pkt[at + hl.min(188 - at)..].to_vec()));
                }
            } else if let Some((_, data)) = last[si].as_mut() {
                data.extend_from_slice(&pkt[at..]);
            }
        }
        self.w.seek(saved);
        let ends = self.streams.iter().enumerate().filter_map(|(si, s)| {
            let frame = s.last_dur.max(1);
            let pes = last[si].as_ref().and_then(|(t, data)| {
                let ticks = audio_ticks(s.kind, data);
                (ticks > 0).then_some(t + ticks)
            });
            pes.into_iter().chain(latest[si].map(|t| t + frame)).max()
        });
        ends.max().map(|e| (e - origin).max(0))
    }

    /// The nearest packet boundary at or before `pos`.
    fn align(&self, pos: u64) -> u64 {
        let rel = pos.saturating_sub(self.first_pos);
        self.first_pos + rel / self.psize as u64 * self.psize as u64
    }

    /// The next whole TS packet (188 bytes, lead and trailer dropped) and where it starts. The
    /// stream is resynchronised if the sync byte isn't where it should be.
    fn next_raw(&mut self) -> Result<Option<(u64, [u8; 188])>> {
        loop {
            let pos = self.w.pos();
            let got = self.w.peek(self.psize)?;
            if got.len() < self.psize {
                return Ok(None);
            }
            if got[self.lead] == 0x47 {
                let mut out = [0u8; 188];
                out.copy_from_slice(&got[self.lead..self.lead + 188]);
                self.w.seek(pos + self.psize as u64);
                return Ok(Some((pos, out)));
            }
            // lost sync: look for the next position where several packets in a row start right
            self.warn(format!("lost sync at byte {pos}"));
            let mut p = pos + 1;
            loop {
                self.w.seek(p);
                let probe = self.w.peek(self.psize * 6 + 8)?.to_vec();
                if probe.len() < self.psize * 2 + self.lead + 1 {
                    return Ok(None);
                }
                let mut found = None;
                let n = probe.len().saturating_sub(self.psize * 3);
                for i in 0..n.max(1) {
                    let ok = (0..3).all(|k| probe.get(i + self.lead + k * self.psize) == Some(&0x47));
                    if ok {
                        found = Some(i);
                        break;
                    }
                }
                match found {
                    Some(i) => {
                        self.w.seek(p + i as u64);
                        break;
                    }
                    None => p += n.max(1) as u64,
                }
            }
        }
    }

    /// Takes the next TS packet. False at the end of the data.
    fn pump(&mut self) -> Result<bool> {
        let r = match self.next_raw() {
            Ok(Some(r)) => r,
            Ok(None) => {
                if !self.flushed {
                    self.flushed = true;
                    self.finish_all();
                }
                return Ok(false);
            }
            Err(e) if is_eof(&e) => {
                if !self.flushed {
                    self.flushed = true;
                    self.finish_all();
                }
                return Ok(false);
            }
            Err(e) => return Err(e),
        };
        self.ts_packet(r.0, &r.1);
        Ok(true)
    }

    fn ts_packet(&mut self, pos: u64, p: &[u8; 188]) {
        if p[1] & 0x80 != 0 {
            if !self.tei_warned {
                self.tei_warned = true;
                self.warn("packets marked as damaged by the transmission were skipped");
            }
            return;
        }
        let pusi = p[1] & 0x40 != 0;
        let pid = (((p[1] & 0x1F) as u16) << 8) | p[2] as u16;
        if pid == 0x1FFF {
            return;
        }
        let afc = (p[3] >> 4) & 3;
        let cc = p[3] & 0x0F;
        let mut at = 4usize;
        let mut rai = false;
        if afc & 2 != 0 {
            let l = p[4] as usize;
            if l > 183 {
                return;
            }
            at = 5 + l;
            if l > 0 {
                let f = p[5];
                if f & 0x80 != 0 {
                    self.jump_pending = true;
                    self.warn(format!("a discontinuity was flagged (PID {pid})"));
                }
                rai = f & 0x40 != 0;
            }
        }
        if afc & 1 == 0 || at >= 188 {
            return;
        }
        if p[3] & 0xC0 != 0 {
            if !self.scrambled {
                self.scrambled = true;
                self.warn("part of the stream is scrambled and can't be read");
            }
            return;
        }
        let payload = &p[at..];
        if pid == 0 {
            if self.cc_ok_table(pid, cc) {
                self.table(pid, pusi, payload);
            }
            return;
        }
        if Some(pid) == self.pmt_pid {
            if self.cc_ok_table(pid, cc) {
                self.table(pid, pusi, payload);
            }
            return;
        }
        let Some(&si) = self.by_pid.get(&pid) else { return };
        // continuity
        let last = self.streams[si].last_cc;
        self.streams[si].last_cc = Some(cc);
        if let Some(l) = last {
            if cc == l {
                return; // a duplicate
            }
            if cc != (l + 1) & 0x0F {
                self.warn(format!("continuity errors (PID {pid}): packets are missing"));
                // what's been gathered of this PES is incomplete
                let s = &mut self.streams[si];
                s.buf.clear();
                s.started = false;
                s.want = None;
                if !pusi {
                    return;
                }
            }
        }
        if !self.streams[si].selected && self.streams[si].ready {
            return;
        }
        if pusi {
            self.finish_pes(si);
            let s = &mut self.streams[si];
            s.buf.clear();
            s.buf.extend_from_slice(payload);
            s.started = true;
            s.start_pos = pos;
            s.rai = rai;
            s.want = (payload.len() >= 6)
                .then(|| ((payload[4] as usize) << 8) | payload[5] as usize)
                .filter(|l| *l > 0)
                .map(|l| l + 6);
        } else if self.streams[si].started {
            let s = &mut self.streams[si];
            if s.buf.len() + payload.len() > MAX_PES {
                s.buf.clear();
                s.started = false;
                return;
            }
            s.buf.extend_from_slice(payload);
        }
        if let Some(w) = self.streams[si].want
            && self.streams[si].started
            && self.streams[si].buf.len() >= w
        {
            self.finish_pes(si);
        }
    }

    fn cc_ok_table(&mut self, pid: u16, cc: u8) -> bool {
        let slot = if pid == 0 { &mut self.pat_cc } else { &mut self.pmt_cc };
        let ok = match *slot {
            Some(l) => cc != l,
            None => true,
        };
        *slot = Some(cc);
        ok
    }

    /// A section of the PAT or PMT, put together from its packets.
    fn table(&mut self, pid: u16, pusi: bool, payload: &[u8]) {
        let buf = self.section.entry(pid).or_default();
        if pusi {
            let skip = payload.first().copied().unwrap_or(0) as usize;
            let Some(rest) = payload.get(1 + skip..) else { return };
            buf.clear();
            buf.extend_from_slice(rest);
        } else {
            if buf.is_empty() {
                return;
            }
            buf.extend_from_slice(payload);
        }
        if buf.len() < 3 {
            return;
        }
        let len = (((buf[1] & 0x0F) as usize) << 8) | buf[2] as usize;
        if buf.len() < 3 + len {
            return;
        }
        let sec: Vec<u8> = buf[..3 + len].to_vec();
        buf.clear();
        if sec.len() < 12 || crc32(&sec) != 0 {
            return;
        }
        match (pid, sec[0]) {
            (0, 0x00) => self.pat(&sec),
            (_, 0x02) => self.pmt(&sec),
            _ => {}
        }
    }

    fn pat(&mut self, s: &[u8]) {
        if self.pmt_pid.is_some() {
            return;
        }
        let end = s.len() - 4;
        let mut i = 8;
        while i + 4 <= end {
            let program = ((s[i] as u16) << 8) | s[i + 1] as u16;
            let pid = (((s[i + 2] & 0x1F) as u16) << 8) | s[i + 3] as u16;
            if program != 0 {
                self.pmt_pid = Some(pid);
                self.program = Some(program);
                return;
            }
            i += 4;
        }
    }

    fn pmt(&mut self, s: &[u8]) {
        if !self.streams.is_empty() {
            return;
        }
        let program = ((s[3] as u16) << 8) | s[4] as u16;
        if Some(program) != self.program {
            return;
        }
        let end = s.len() - 4;
        let info = (((s[10] & 0x0F) as usize) << 8) | s[11] as usize;
        let mut i = 12 + info;
        while i + 5 <= end {
            let stream_type = s[i];
            let pid = (((s[i + 1] & 0x1F) as u16) << 8) | s[i + 2] as u16;
            let es = (((s[i + 3] & 0x0F) as usize) << 8) | s[i + 4] as usize;
            let desc = s.get(i + 5..(i + 5 + es).min(end)).unwrap_or(&[]);
            i += 5 + es;
            self.add_stream(stream_type, pid, desc);
        }
    }

    fn add_stream(&mut self, stream_type: u8, pid: u16, desc: &[u8]) {
        // descriptors: language, registration, AC-3, E-AC-3, extension
        let mut lang = None;
        let mut reg = None;
        let mut ac3 = false;
        let mut eac3 = false;
        let mut opus_ch = 0u8;
        let mut j = 0;
        while j + 2 <= desc.len() {
            let tag = desc[j];
            let l = desc[j + 1] as usize;
            let Some(body) = desc.get(j + 2..j + 2 + l) else { break };
            match tag {
                0x0A if l >= 4 => lang = Some(String::from_utf8_lossy(&body[..3]).to_ascii_lowercase()),
                0x05 if l >= 4 => reg = Some([body[0], body[1], body[2], body[3]]),
                0x6A => ac3 = true,
                0x7A => eac3 = true,
                0x7F if l >= 2 && body[0] == 0x80 => opus_ch = body[1],
                _ => {}
            }
            j += 2 + l;
        }
        let (kind, tk, codec) = match stream_type {
            0x01 | 0x02 => (Kind::Mpeg2, TrackKind::Video, Codec::Mpeg2),
            0x10 => (Kind::Other, TrackKind::Video, Codec::Mpeg4Part2),
            0x1B => (Kind::H264, TrackKind::Video, Codec::H264),
            0x24 => (Kind::Hevc, TrackKind::Video, Codec::Hevc),
            0x03 | 0x04 => (Kind::Mpeg1Audio, TrackKind::Audio, Codec::Mp3),
            0x0F => (Kind::Aac, TrackKind::Audio, Codec::Aac),
            0x11 => (Kind::Other, TrackKind::Audio, Codec::Unknown("ts:0x11 (AAC in LATM)".into())),
            0x81 => (Kind::Ac3, TrackKind::Audio, Codec::Ac3),
            0x87 => (Kind::Eac3, TrackKind::Audio, Codec::Eac3),
            0x06 => match reg {
                _ if ac3 || reg == Some(*b"AC-3") => (Kind::Ac3, TrackKind::Audio, Codec::Ac3),
                _ if eac3 || reg == Some(*b"EAC3") => (Kind::Eac3, TrackKind::Audio, Codec::Eac3),
                Some(r) if &r == b"Opus" => (Kind::Opus, TrackKind::Audio, Codec::Opus),
                _ => return,
            },
            _ => return,
        };
        let si = self.streams.len();
        let ti = self.tracks.len();
        self.streams.push(Es {
            pid,
            kind,
            track: ti,
            buf: vec![],
            started: false,
            want: None,
            start_pos: 0,
            rai: false,
            last_cc: None,
            sps: vec![],
            pps: vec![],
            vps: vec![],
            // streams with nothing to extract are ready at once
            ready: !matches!(
                kind,
                Kind::H264
                    | Kind::Hevc
                    | Kind::Aac
                    | Kind::Mpeg1Audio
                    | Kind::Ac3
                    | Kind::Eac3
                    | Kind::Mpeg2
                    | Kind::Opus
            ),
            need_key: tk == TrackKind::Video,
            selected: true,
            next_pts: None,
            held: None,
            last_dur: 0,
            first_ts: None,
            deltas: vec![],
            opus_channels: opus_ch,
            mpeg2_frame: None,
            mpeg2_base: None,
            mpeg2_last_dts: None,
        });
        self.by_pid.insert(pid, si);
        let first_of_kind = !self.tracks.iter().any(|t| t.kind == tk);
        self.tracks.push(Track {
            index: ti,
            id: pid as u64,
            kind: tk,
            codec,
            config: Bytes::new(),
            alpha_config: None,
            timebase: Timebase::MPEG,
            duration: None,
            samples: None,
            video: None,
            audio: None,
            language: lang.or(Some("und".into())),
            title: None,
            default: first_of_kind,
        });
    }

    /// Ends every open PES (the end of the data).
    fn finish_all(&mut self) {
        for si in 0..self.streams.len() {
            self.finish_pes(si);
        }
        for si in 0..self.streams.len() {
            if let Some((mut p, pos)) = self.streams[si].held.take() {
                if p.duration == 0 {
                    p.duration = self.streams[si].last_dur;
                }
                self.queue.push_back(Queued { p, pos });
            }
        }
    }

    /// Unwraps a 33-bit timestamp into the continuing timeline.
    fn unwrap_ts(&mut self, raw: i64, ref_pos: u64) -> i64 {
        let Some(last) = self.last_ts else {
            self.last_ts = Some(raw);
            return raw + self.shift;
        };
        let mut v = last - last.rem_euclid(WRAP) + raw;
        if v - last > WRAP / 2 {
            v -= WRAP;
        } else if last - v > WRAP / 2 {
            v += WRAP;
        }
        let off = (v - last).abs();
        if off > JUMP || (self.jump_pending && off > 45_000) {
            // the timeline jumped: carry on from where it was
            self.shift = self.max_out + 3_600 - v;
            self.warn(format!("the timeline jumps at byte {ref_pos}; it carries on from there"));
        }
        self.jump_pending = false;
        self.last_ts = Some(v);
        v + self.shift
    }

    fn finish_pes(&mut self, si: usize) {
        if !self.streams[si].started {
            return;
        }
        let pes = std::mem::take(&mut self.streams[si].buf);
        self.streams[si].started = false;
        let want = self.streams[si].want.take();
        let pos = self.streams[si].start_pos;
        let rai = self.streams[si].rai;
        let pes = match want {
            Some(w) if pes.len() > w => &pes[..w],
            Some(w) if pes.len() < w => {
                // cut short by the end of the data or by loss
                &pes[..]
            }
            _ => &pes[..],
        };
        let Some((hl, pts, dts)) = pes_header(pes) else { return };
        let payload = &pes[hl..];
        if payload.is_empty() {
            return;
        }
        let (pts_a, dts_a) = match dts.or(pts) {
            Some(d) => {
                // the decode time carries the timeline; the presentation time is its offset
                let d_abs = self.unwrap_ts(d, pos);
                let p_abs = match pts {
                    Some(p) => {
                        let x = (p - d).rem_euclid(WRAP);
                        d_abs + if x >= WRAP / 2 { x - WRAP } else { x }
                    }
                    None => d_abs,
                };
                (Some(p_abs), Some(d_abs))
            }
            None => (None, None),
        };
        let kind = self.streams[si].kind;
        if let Some(p) = pts_a.or(dts_a)
            && self.streams[si].first_ts.is_none()
        {
            self.streams[si].first_ts = Some(p);
        }
        match kind {
            Kind::H264 | Kind::Hevc => self.video_unit(si, payload, pts_a, dts_a, pos, rai),
            Kind::Mpeg2 => self.mpeg2_unit(si, payload, pts_a, dts_a, pos, rai),
            Kind::Aac => self.aac_units(si, payload, pts_a, pos),
            Kind::Mpeg1Audio => self.mpeg_audio_units(si, payload, pts_a, pos),
            Kind::Ac3 | Kind::Eac3 => self.ac3_units(si, payload, pts_a, pos),
            Kind::Opus => self.opus_units(si, payload, pts_a, pos),
            Kind::Other => {
                if let (Some(p), true) = (pts_a, self.streams[si].selected) {
                    let track = self.streams[si].track;
                    self.push(
                        si,
                        Packet {
                            track,
                            pts: p,
                            dts: dts_a.unwrap_or(p),
                            duration: 0,
                            keyframe: true,
                            data: Bytes::copy_from_slice(payload),
                            alpha: None,
                        },
                        pos,
                    );
                }
            }
        }
    }

    /// Queues a packet (absolute timestamps; the origin comes off when it's read).
    fn push(&mut self, si: usize, p: Packet, pos: u64) {
        self.max_out = self.max_out.max(p.dts.max(p.pts));
        let s = &mut self.streams[si];
        if !s.selected {
            return;
        }
        self.queue.push_back(Queued { p, pos });
    }

    /// Video comes out one packet late so its length is the next decode time's distance.
    fn push_video(&mut self, si: usize, p: Packet, pos: u64) {
        // the held picture counts as shown already: a jump in the timeline carries on after it
        self.max_out = self.max_out.max(p.dts.max(p.pts));
        let prev = self.streams[si].held.replace((p, pos));
        if let Some((mut prev, ppos)) = prev {
            let next_dts = self.streams[si].held.as_ref().map(|h| h.0.dts).unwrap_or(prev.dts);
            let d = next_dts - prev.dts;
            if d > 0 {
                prev.duration = d;
                self.streams[si].last_dur = d;
                if self.streams[si].deltas.len() < 64 {
                    self.streams[si].deltas.push(d);
                }
            } else {
                prev.duration = self.streams[si].last_dur;
            }
            self.push(si, prev, ppos);
        }
    }

    fn video_unit(&mut self, si: usize, data: &[u8], pts: Option<i64>, dts: Option<i64>, pos: u64, rai: bool) {
        let _ = rai;
        let hevc = self.streams[si].kind == Kind::Hevc;
        let nals = annexb_nals(data);
        if nals.is_empty() {
            return;
        }
        let mut out = Vec::with_capacity(data.len() + nals.len());
        let mut key = false;
        for n in &nals {
            let ty = if hevc { (n[0] >> 1) & 0x3F } else { n[0] & 0x1F };
            if hevc {
                match ty {
                    32 => self.keep_set(si, 0, n),
                    33 => self.keep_set(si, 1, n),
                    34 => self.keep_set(si, 2, n),
                    16..=23 => key = true,
                    35 => continue,
                    _ => {}
                }
            } else {
                match ty {
                    7 => self.keep_set(si, 1, n),
                    8 => self.keep_set(si, 2, n),
                    5 => key = true,
                    6 if sei_has_recovery_point(&n[1..]) => key = true,
                    9 => continue,
                    _ => {}
                }
            }
            out.extend_from_slice(&(n.len() as u32).to_be_bytes());
            out.extend_from_slice(n);
        }
        if key && !self.streams[si].ready {
            self.build_video_config(si);
        }
        let s = &mut self.streams[si];
        if s.need_key {
            if !key {
                return;
            }
            s.need_key = false;
        }
        let (Some(p), Some(d)) = (pts, dts) else { return };
        let track = s.track;
        self.push_video(
            si,
            Packet { track, pts: p, dts: d, duration: 0, keyframe: key, data: Bytes::from(out), alpha: None },
            pos,
        );
    }

    /// Remembers a parameter set (kind: 0 VPS, 1 SPS, 2 PPS), the distinct ones, a few of each.
    fn keep_set(&mut self, si: usize, kind: u8, nal: &[u8]) {
        let s = &mut self.streams[si];
        if s.ready {
            return;
        }
        let list = match kind {
            0 => &mut s.vps,
            1 => &mut s.sps,
            _ => &mut s.pps,
        };
        if list.len() < 8 && !list.iter().any(|x| x == nal) {
            list.push(nal.to_vec());
        }
    }

    fn build_video_config(&mut self, si: usize) {
        let s = &self.streams[si];
        let hevc = s.kind == Kind::Hevc;
        let sps = s.sps.first().cloned();
        let pps: Vec<&[u8]> = s.pps.iter().map(|v| v.as_slice()).collect();
        let vps: Vec<&[u8]> = s.vps.iter().map(|v| v.as_slice()).collect();
        let (Some(sps), false) = (sps, pps.is_empty()) else { return };
        let config = if hevc { build_hvcc(&vps, &sps, &pps) } else { build_avcc(&sps, &pps) };
        let Some(config) = config else { return };
        let ti = s.track;
        let codec = self.tracks[ti].codec.clone();
        let params = headers::video_params(&codec, &config);
        let info = if hevc { conf::parse_hevc_sps(&sps) } else { conf::parse_h264_sps(&sps) };
        let (w, h) =
            params.as_ref().and_then(|p| p.size).or(info.as_ref().map(|i| (i.width, i.height))).unwrap_or((0, 0));
        self.tracks[ti].config = Bytes::from(config);
        self.tracks[ti].video = Some(VideoInfo {
            width: w,
            height: h,
            rotation: Rotation::None,
            flip: false,
            pixel_aspect: params.as_ref().and_then(|p| p.sample_aspect).unwrap_or(Rational::new(1, 1)),
            colour: params.as_ref().and_then(|p| p.colour).unwrap_or(Colour::UNSPECIFIED),
            frame_rate: params.as_ref().and_then(|p| p.frame_rate),
            bit_depth: params.as_ref().map(|p| p.bit_depth).unwrap_or(8),
            chroma_shift: params.as_ref().map(|p| p.chroma_shift).unwrap_or((1, 1)),
            alpha: false,
        });
        self.streams[si].ready = true;
    }

    fn mpeg2_unit(&mut self, si: usize, data: &[u8], pts: Option<i64>, dts: Option<i64>, pos: u64, rai: bool) {
        // sequence header: size and frame rate; GOP header: temporal references start again;
        // picture header: temporal reference (display order in the GOP) and coding type (1 = I)
        let mut key = rai;
        let mut i = 0;
        let mut seen_pic = false;
        let mut tref = None;
        while i + 4 <= data.len() {
            if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
                if data[i + 3] == 0xB3
                    && i + 8 <= data.len()
                    && let Some(f) = mpeg2_frame_ticks(data[i + 7] & 0x0F)
                {
                    self.streams[si].mpeg2_frame = Some(f);
                }
                if data[i + 3] == 0xB8 && !seen_pic {
                    self.streams[si].mpeg2_base = None;
                }
                match data[i + 3] {
                    0xB3 if i + 8 <= data.len() && !self.streams[si].ready => {
                        let w = ((data[i + 4] as u32) << 4) | (data[i + 5] as u32 >> 4);
                        let h = (((data[i + 5] & 0x0F) as u32) << 8) | data[i + 6] as u32;
                        let ti = self.streams[si].track;
                        self.tracks[ti].video = Some(VideoInfo {
                            width: w,
                            height: h,
                            rotation: Rotation::None,
                            flip: false,
                            pixel_aspect: Rational::new(1, 1),
                            colour: Colour::UNSPECIFIED,
                            frame_rate: None,
                            bit_depth: 8,
                            chroma_shift: (1, 1),
                            alpha: false,
                        });
                        self.streams[si].ready = true;
                    }
                    0x00 if i + 6 <= data.len() && !seen_pic => {
                        seen_pic = true;
                        tref = Some(((data[i + 4] as u32) << 2) | (data[i + 5] as u32 >> 6));
                        key = (data[i + 5] >> 3) & 7 == 1;
                    }
                    _ => {}
                }
                i += 4;
            } else {
                i += 1;
            }
        }
        let s = &mut self.streams[si];
        if s.need_key {
            if !key {
                return;
            }
            s.need_key = false;
        }
        // a PES needn't carry a timestamp (one at least every 0.7 s): a picture without one is
        // timed from its temporal reference and the frame rate, after one that had one
        let (p, d) = match (pts, dts, s.mpeg2_frame, tref) {
            (Some(p), Some(d), frame, tref) => {
                if let (Some(f), Some(t)) = (frame, tref) {
                    s.mpeg2_base = Some(p - (t as f64 * f).round() as i64);
                }
                (p, d)
            }
            (None, _, Some(f), Some(t)) => match (s.mpeg2_base, s.mpeg2_last_dts) {
                (Some(base), Some(last)) => (base + (t as f64 * f).round() as i64, last + f.round() as i64),
                _ => return,
            },
            _ => return,
        };
        s.mpeg2_last_dts = Some(d);
        let track = s.track;
        self.push_video(
            si,
            Packet {
                track,
                pts: p,
                dts: d,
                duration: 0,
                keyframe: key,
                data: Bytes::copy_from_slice(data),
                alpha: None,
            },
            pos,
        );
    }

    fn aac_units(&mut self, si: usize, data: &[u8], pts: Option<i64>, pos: u64) {
        let mut i = 0;
        let mut at = pts.or(self.streams[si].next_pts);
        let ti = self.streams[si].track;
        while i + 7 <= data.len() {
            if data[i] != 0xFF || data[i + 1] & 0xF6 != 0xF0 {
                i += 1;
                continue;
            }
            let protection_absent = data[i + 1] & 1 != 0;
            let object = ((data[i + 2] >> 6) & 3) + 1;
            let freq_idx = (data[i + 2] >> 2) & 0x0F;
            let chans = ((data[i + 2] & 1) << 2) | (data[i + 3] >> 6);
            let flen =
                (((data[i + 3] & 3) as usize) << 11) | ((data[i + 4] as usize) << 3) | (data[i + 5] as usize >> 5);
            let hlen = if protection_absent { 7 } else { 9 };
            let Some(rate) = conf::aac_rate(freq_idx) else {
                i += 1;
                continue;
            };
            if flen < hlen || i + flen > data.len() {
                break;
            }
            if !self.streams[si].ready {
                let ch = if chans == 7 { 8 } else { chans };
                let asc = build_asc(object, rate, ch, None);
                let params = headers::audio_params(&Codec::Aac, &asc);
                self.tracks[ti].config = Bytes::from(asc);
                self.tracks[ti].audio = Some(AudioInfo {
                    rate: params.as_ref().map(|p| p.rate).unwrap_or(rate),
                    channels: params.as_ref().map(|p| p.channels).unwrap_or(ch as u16),
                    bits: 0,
                    frame_samples: 1024,
                    priming: 0,
                });
                self.streams[si].ready = true;
            }
            let dur = (1024i64 * 90_000 + rate as i64 / 2) / rate as i64;
            if let Some(t) = at {
                let frame = Packet {
                    track: ti,
                    pts: t,
                    dts: t,
                    duration: dur,
                    keyframe: true,
                    data: Bytes::copy_from_slice(&data[i + hlen..i + flen]),
                    alpha: None,
                };
                self.push(si, frame, pos);
                // exact frame times: n frames of 1024 samples from the PES time
                at = Some(t + dur);
            }
            self.streams[si].last_dur = dur;
            i += flen;
        }
        self.streams[si].next_pts = at;
    }

    fn mpeg_audio_units(&mut self, si: usize, data: &[u8], pts: Option<i64>, pos: u64) {
        let ti = self.streams[si].track;
        let mut at = pts.or(self.streams[si].next_pts);
        let mut i = 0;
        while i + 4 <= data.len() {
            let Some(h) = mpeg_audio_header(&data[i..]) else {
                i += 1;
                continue;
            };
            if i + h.len > data.len() {
                break;
            }
            if !self.streams[si].ready {
                if h.layer == 3 {
                    self.tracks[ti].audio = Some(AudioInfo {
                        rate: h.rate,
                        channels: h.channels,
                        bits: 0,
                        frame_samples: h.samples,
                        priming: 0,
                    });
                } else {
                    self.tracks[ti].codec = Codec::Unknown(format!("MPEG audio layer {}", h.layer));
                    self.tracks[ti].audio = Some(AudioInfo {
                        rate: h.rate,
                        channels: h.channels,
                        bits: 0,
                        frame_samples: h.samples,
                        priming: 0,
                    });
                }
                self.streams[si].ready = true;
            }
            let dur = (h.samples as i64 * 90_000 + h.rate as i64 / 2) / h.rate as i64;
            if let Some(t) = at {
                let frame = Packet {
                    track: ti,
                    pts: t,
                    dts: t,
                    duration: dur,
                    keyframe: true,
                    data: Bytes::copy_from_slice(&data[i..i + h.len]),
                    alpha: None,
                };
                self.push(si, frame, pos);
                at = Some(t + dur);
            }
            self.streams[si].last_dur = dur;
            i += h.len;
        }
        self.streams[si].next_pts = at;
    }

    fn ac3_units(&mut self, si: usize, data: &[u8], pts: Option<i64>, pos: u64) {
        let ti = self.streams[si].track;
        let eac3 = self.streams[si].kind == Kind::Eac3;
        let mut at = pts.or(self.streams[si].next_pts);
        let mut i = 0;
        while i + 8 <= data.len() {
            if data[i] != 0x0B || data[i + 1] != 0x77 {
                i += 1;
                continue;
            }
            let Some((len, rate, ch, samples)) = ac3_frame(&data[i..], eac3) else {
                i += 1;
                continue;
            };
            if i + len > data.len() {
                break;
            }
            if !self.streams[si].ready {
                self.tracks[ti].audio = Some(AudioInfo {
                    rate,
                    channels: ch,
                    bits: 0,
                    frame_samples: if eac3 { 0 } else { samples },
                    priming: 0,
                });
                self.streams[si].ready = true;
            }
            let dur = (samples as i64 * 90_000 + rate as i64 / 2) / rate as i64;
            if let Some(t) = at {
                let frame = Packet {
                    track: ti,
                    pts: t,
                    dts: t,
                    duration: dur,
                    keyframe: true,
                    data: Bytes::copy_from_slice(&data[i..i + len]),
                    alpha: None,
                };
                self.push(si, frame, pos);
                at = Some(t + dur);
            }
            self.streams[si].last_dur = dur;
            i += len;
        }
        self.streams[si].next_pts = at;
    }

    /// Opus access units, each behind a control header (ETSI TS 102 366 annex / the Opus in
    /// MPEG-TS mapping): an 11-bit prefix, trim and extension flags, and the unit's size.
    fn opus_units(&mut self, si: usize, data: &[u8], pts: Option<i64>, pos: u64) {
        let ti = self.streams[si].track;
        let mut at = pts.or(self.streams[si].next_pts);
        let mut i = 0;
        while i + 3 <= data.len() {
            if data[i] != 0x7F || data[i + 1] & 0xE0 != 0xE0 {
                i += 1;
                continue;
            }
            let flags = data[i + 1];
            let mut p = i + 2;
            let mut size = 0usize;
            loop {
                let Some(&b) = data.get(p) else { return };
                p += 1;
                size += b as usize;
                if b != 255 {
                    break;
                }
            }
            if flags & 0x10 != 0 {
                p += 2;
            }
            if flags & 0x08 != 0 {
                p += 2;
            }
            if flags & 0x04 != 0 {
                let Some(&l) = data.get(p) else { return };
                p += 1 + l as usize;
            }
            let Some(au) = data.get(p..p + size) else { break };
            let samples = crate::demux::ogg::opus_packet_samples(au).unwrap_or(960);
            if !self.streams[si].ready {
                let ch = if self.streams[si].opus_channels == 0 { 2 } else { self.streams[si].opus_channels.min(2) };
                let head = headers::opus::OpusHead {
                    channels: ch,
                    pre_skip: 312,
                    input_rate: 48000,
                    output_gain: 0,
                    mapping_family: 0,
                    mapping: None,
                };
                self.tracks[ti].config = Bytes::from(head.to_bytes());
                self.tracks[ti].audio =
                    Some(AudioInfo { rate: 48000, channels: ch as u16, bits: 0, frame_samples: 0, priming: 312 });
                self.streams[si].ready = true;
            }
            let dur = samples as i64 * 90_000 / 48_000;
            if let Some(t) = at {
                let frame = Packet {
                    track: ti,
                    pts: t,
                    dts: t,
                    duration: dur,
                    keyframe: true,
                    data: Bytes::copy_from_slice(au),
                    alpha: None,
                };
                self.push(si, frame, pos);
                at = Some(t + dur);
            }
            self.streams[si].last_dur = dur;
            i = p + size;
        }
        self.streams[si].next_pts = at;
    }

    /// Resets reading to `pos` (a packet boundary): nothing half-read carries over.
    fn reset_to(&mut self, pos: u64, epoch: Option<i64>) {
        self.queue.clear();
        for s in &mut self.streams {
            s.buf.clear();
            s.started = false;
            s.want = None;
            s.last_cc = None;
            s.held = None;
            s.next_pts = None;
            s.mpeg2_base = None;
            s.mpeg2_last_dts = None;
            s.need_key = self.tracks[s.track].kind == TrackKind::Video;
        }
        self.pat_cc = None;
        self.pmt_cc = None;
        self.last_ts = epoch;
        self.shift = 0;
        self.jump_pending = false;
        self.eof = false;
        self.flushed = false;
        self.w.seek(pos);
    }

    /// The first PES start of a PID at or after `pos`: (where, timestamp near the stream's own
    /// start epoch).
    fn probe_ts(&mut self, pos: u64, pid: u16, first_abs: i64, limit: u64) -> Option<(u64, i64)> {
        self.w.seek(self.align(pos));
        let start = self.w.pos();
        while self.w.pos() - start < limit {
            let (at, pkt) = self.next_raw().ok().flatten()?;
            if pkt[1] & 0x40 == 0 || (((pkt[1] & 0x1F) as u16) << 8 | pkt[2] as u16) != pid {
                continue;
            }
            let afc = (pkt[3] >> 4) & 3;
            if afc & 1 == 0 {
                continue;
            }
            let off = if afc & 2 != 0 { 5 + pkt[4] as usize } else { 4 };
            if off >= 188 {
                continue;
            }
            if let Some((_, pts, dts)) = pes_header(&pkt[off..])
                && let Some(t) = dts.or(pts)
            {
                return Some((at, unwrap_near_start(t, first_abs)));
            }
        }
        None
    }

    /// Reads forward from `pos` for the sync packet of `track` for `target` (absolute ticks).
    fn scan_sync(&mut self, pos: u64, track: usize, video: bool, target: i64, mode: SeekMode) -> Result<ScanResult> {
        self.reset_to(pos, Some(target));
        let mut best: Option<(u64, i64)> = None;
        let mut first_seen: Option<i64> = None;
        loop {
            while let Some(q) = self.queue.pop_front() {
                if q.p.track != track {
                    continue;
                }
                first_seen.get_or_insert(q.p.pts);
                if video && !q.p.keyframe {
                    continue;
                }
                match mode {
                    SeekMode::SyncBefore => {
                        if q.p.pts <= target {
                            best = Some((q.pos, q.p.pts));
                        } else {
                            return Ok(ScanResult::Done(best, first_seen));
                        }
                    }
                    SeekMode::SyncAfter => {
                        if q.p.pts >= target {
                            return Ok(ScanResult::Done(Some((q.pos, q.p.pts)), first_seen));
                        }
                        best = Some((q.pos, q.p.pts));
                    }
                }
            }
            if !self.pump()? {
                // the end: the last queued units (held video) are flushed by pump
                if self.queue.is_empty() {
                    return Ok(ScanResult::Done(best, first_seen));
                }
            }
        }
    }
}

enum ScanResult {
    /// (the sync packet's PES start and absolute pts, the first pts seen)
    Done(Option<(u64, i64)>, Option<i64>),
}

/// The timestamp `raw` placed in the epoch that starts at `start` (a little earlier counts).
/// 90 kHz ticks a picture lasts at an MPEG-2 sequence header's `frame_rate_code`.
fn mpeg2_frame_ticks(code: u8) -> Option<f64> {
    let (num, den) = match code {
        1 => (24000.0, 1001.0),
        2 => (24.0, 1.0),
        3 => (25.0, 1.0),
        4 => (30000.0, 1001.0),
        5 => (30.0, 1.0),
        6 => (50.0, 1.0),
        7 => (60000.0, 1001.0),
        8 => (60.0, 1.0),
        _ => return None,
    };
    Some(90_000.0 * den / num)
}

fn unwrap_near_start(raw: i64, start: i64) -> i64 {
    let floor = start - 5 * 90_000;
    let mut v = raw;
    if v < floor {
        v += ((floor - v) + WRAP - 1) / WRAP * WRAP;
    }
    v
}

/// Whether SEI payload bytes hold a recovery point message (payload type 6).
fn sei_has_recovery_point(sei: &[u8]) -> bool {
    let mut i = 0;
    while i + 2 <= sei.len() {
        let mut ty = 0usize;
        while i < sei.len() && sei[i] == 0xFF {
            ty += 255;
            i += 1;
        }
        let Some(&b) = sei.get(i) else { return false };
        ty += b as usize;
        i += 1;
        let mut size = 0usize;
        while i < sei.len() && sei[i] == 0xFF {
            size += 255;
            i += 1;
        }
        let Some(&b) = sei.get(i) else { return false };
        size += b as usize;
        i += 1;
        if ty == 6 {
            return true;
        }
        if ty == 0 && size == 0 {
            return false;
        }
        i += size;
    }
    false
}

/// How long the whole sound frames in `data` (a PES's payload) last, in 90 kHz ticks.
fn audio_ticks(kind: Kind, data: &[u8]) -> i64 {
    let ticks = |samples: u32, rate: u32| (samples as i64 * 90_000 + rate as i64 / 2) / rate.max(1) as i64;
    let mut total = 0;
    let mut i = 0;
    match kind {
        Kind::Aac => {
            while i + 7 <= data.len() {
                if data[i] != 0xFF || data[i + 1] & 0xF6 != 0xF0 {
                    i += 1;
                    continue;
                }
                let flen =
                    (((data[i + 3] & 3) as usize) << 11) | ((data[i + 4] as usize) << 3) | (data[i + 5] as usize >> 5);
                let Some(rate) = conf::aac_rate((data[i + 2] >> 2) & 0x0F) else {
                    i += 1;
                    continue;
                };
                if flen < 7 || i + flen > data.len() {
                    break;
                }
                total += ticks(1024, rate);
                i += flen;
            }
        }
        Kind::Mpeg1Audio => {
            while i + 4 <= data.len() {
                let Some(h) = mpeg_audio_header(&data[i..]) else {
                    i += 1;
                    continue;
                };
                if i + h.len > data.len() {
                    break;
                }
                total += ticks(h.samples, h.rate);
                i += h.len;
            }
        }
        Kind::Ac3 | Kind::Eac3 => {
            while i + 8 <= data.len() {
                let found = (data[i] == 0x0B && data[i + 1] == 0x77)
                    .then(|| ac3_frame(&data[i..], kind == Kind::Eac3))
                    .flatten();
                let Some((len, rate, _, samples)) = found else {
                    i += 1;
                    continue;
                };
                if i + len > data.len() {
                    break;
                }
                total += ticks(samples, rate);
                i += len;
            }
        }
        Kind::Opus => {
            while i + 3 <= data.len() {
                if data[i] != 0x7F || data[i + 1] & 0xE0 != 0xE0 {
                    i += 1;
                    continue;
                }
                let flags = data[i + 1];
                let mut p = i + 2;
                let mut size = 0usize;
                loop {
                    let Some(&b) = data.get(p) else { return total };
                    p += 1;
                    size += b as usize;
                    if b != 255 {
                        break;
                    }
                }
                p += if flags & 0x10 != 0 { 2 } else { 0 } + if flags & 0x08 != 0 { 2 } else { 0 };
                if flags & 0x04 != 0 {
                    let Some(&l) = data.get(p) else { return total };
                    p += 1 + l as usize;
                }
                let Some(au) = data.get(p..p + size) else { break };
                total += ticks(crate::demux::ogg::opus_packet_samples(au).unwrap_or(960), 48_000);
                i = p + size;
            }
        }
        _ => {}
    }
    total
}

struct MpegAudioHeader {
    layer: u8,
    rate: u32,
    channels: u16,
    samples: u32,
    len: usize,
}

/// An MPEG audio frame header (ISO/IEC 11172-3, 13818-3).
fn mpeg_audio_header(d: &[u8]) -> Option<MpegAudioHeader> {
    if d.len() < 4 || d[0] != 0xFF || d[1] & 0xE0 != 0xE0 {
        return None;
    }
    let version = (d[1] >> 3) & 3; // 3: MPEG-1, 2: MPEG-2, 0: MPEG-2.5
    let layer = 4 - ((d[1] >> 1) & 3); // 1, 2, 3
    if version == 1 || layer == 4 {
        return None;
    }
    let br_idx = (d[2] >> 4) as usize;
    let sr_idx = ((d[2] >> 2) & 3) as usize;
    let pad = ((d[2] >> 1) & 1) as u32;
    if br_idx == 0 || br_idx == 15 || sr_idx == 3 {
        return None;
    }
    let mpeg1 = version == 3;
    const L1: [u32; 15] = [0, 32, 64, 96, 128, 160, 192, 224, 256, 288, 320, 352, 384, 416, 448];
    const L2: [u32; 15] = [0, 32, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 384];
    const L3: [u32; 15] = [0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320];
    const LS1: [u32; 15] = [0, 32, 48, 56, 64, 80, 96, 112, 128, 144, 160, 176, 192, 224, 256];
    const LS2: [u32; 15] = [0, 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160];
    let kbps = match (mpeg1, layer) {
        (true, 1) => L1[br_idx],
        (true, 2) => L2[br_idx],
        (true, _) => L3[br_idx],
        (false, 1) => LS1[br_idx],
        (false, _) => LS2[br_idx],
    };
    let base = [44100, 48000, 32000][sr_idx];
    let rate = match version {
        3 => base,
        2 => base / 2,
        _ => base / 4,
    };
    let (samples, len) = match layer {
        1 => (384, ((12 * kbps * 1000 / rate + pad) * 4) as usize),
        2 => (1152, (144 * kbps * 1000 / rate + pad) as usize),
        _ => {
            let s = if mpeg1 { 1152 } else { 576 };
            (s, ((s / 8) * kbps * 1000 / rate + pad) as usize)
        }
    };
    if len < 4 {
        return None;
    }
    Some(MpegAudioHeader { layer, rate, channels: if d[3] >> 6 == 3 { 1 } else { 2 }, samples, len })
}

/// An AC-3 or E-AC-3 syncframe: (length in bytes, rate, channels, samples).
fn ac3_frame(d: &[u8], eac3: bool) -> Option<(usize, u32, u16, u32)> {
    const RATES: [u32; 3] = [48000, 44100, 32000];
    const BITRATES: [u32; 19] =
        [32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 384, 448, 512, 576, 640];
    const CHANNELS: [u16; 8] = [2, 1, 2, 3, 3, 4, 4, 5];
    if d.len() < 8 {
        return None;
    }
    // bsid tells which of the two it is: 16 is E-AC-3, up to 8 is AC-3
    let bsid_ac3 = d[5] >> 3;
    if bsid_ac3 <= 10 {
        let fscod = (d[4] >> 6) as usize;
        let frmsizecod = (d[4] & 0x3F) as usize;
        if fscod == 3 || frmsizecod > 37 {
            return None;
        }
        let rate = RATES[fscod];
        let kbps = BITRATES[frmsizecod / 2];
        let words = match fscod {
            0 => kbps * 2,
            2 => kbps * 3,
            _ => (kbps * 1536 * 1000 / (8 * 44100)) / 2 + (frmsizecod & 1) as u32,
        };
        let acmod = (d[6] >> 5) as usize;
        let mut ch = CHANNELS[acmod];
        // LFE sits after the mix levels, which depend on acmod: read the flag bit by bit
        let mut bit = 3usize;
        let rd = |at: usize| -> u8 { (d[6 + at / 8] >> (7 - at % 8)) & 1 };
        if acmod & 1 == 1 && acmod != 1 {
            bit += 2;
        }
        if acmod & 4 != 0 {
            bit += 2;
        }
        if acmod == 2 {
            bit += 2;
        }
        if 6 + bit / 8 < d.len() && rd(bit) == 1 {
            ch += 1;
        }
        if eac3 {
            return None;
        }
        return Some((words as usize * 2, rate, ch, 1536));
    }
    // E-AC-3
    let frmsiz = ((((d[2] & 7) as usize) << 8) | d[3] as usize) + 1;
    let fscod = d[4] >> 6;
    let (rate, blocks) = if fscod == 3 {
        let fscod2 = ((d[4] >> 4) & 3) as usize;
        (RATES.get(fscod2).copied()? / 2, 6)
    } else {
        (RATES[fscod as usize], [1, 2, 3, 6][((d[4] >> 4) & 3) as usize])
    };
    let acmod = ((d[4] >> 1) & 7) as usize;
    let lfe = d[4] & 1;
    Some((frmsiz * 2, rate, CHANNELS[acmod] + lfe as u16, 256 * blocks))
}

/// Finds the packet size (188, 192 with a 4-byte lead, 204) and where the first packet starts.
fn detect_layout(w: &mut Window) -> Result<(usize, usize, u64)> {
    w.seek(0);
    // as much as the search below looks at (a live stream's bytes come slowly)
    let head = w.peek(crate::sniff::TS_SCAN + 204 * 5 + 4)?.to_vec();
    for (psize, lead) in [(188usize, 0usize), (192, 4), (204, 0)] {
        let need = psize * 5;
        for off in 0..head.len().min(crate::sniff::TS_SCAN.max(psize)) {
            if head.len() < off + need {
                break;
            }
            if (0..5).all(|k| head[off + lead + k * psize] == 0x47) {
                return Ok((psize, lead, off as u64));
            }
        }
    }
    Err(invalid("not an MPEG transport stream"))
}

impl Demuxer for TsDemuxer {
    fn format(&self) -> Format {
        Format::MpegTs
    }

    fn tracks(&self) -> &[Track] {
        &self.tracks
    }

    fn duration_ns(&self) -> Option<i64> {
        self.duration_ticks.map(|t| Timebase::MPEG.to_ns(t))
    }

    fn select(&mut self, tracks: &[usize]) {
        for s in &mut self.streams {
            s.selected = tracks.contains(&s.track);
        }
        self.queue.retain(|q| tracks.contains(&q.p.track));
    }

    fn read(&mut self) -> Result<Option<Packet>> {
        loop {
            if let Some(mut q) = self.queue.pop_front() {
                q.p.pts -= self.origin;
                q.p.dts -= self.origin;
                return Ok(Some(q.p));
            }
            if self.eof {
                return Ok(None);
            }
            if !self.pump()? {
                self.eof = true;
            }
        }
    }

    fn seek(&mut self, track: usize, ts: i64, mode: SeekMode) -> Result<i64> {
        let t = self.tracks.get(track).ok_or_else(|| invalid("no such track"))?;
        let video = t.kind == TrackKind::Video;
        let pid = t.id as u16;
        let first_abs = self.streams.iter().filter_map(|s| s.first_ts).min().unwrap_or(0);
        // inside the file's span: the target is also where the scan unwraps the 33-bit timestamps
        // from, and one far outside it (a reader's "from the start", i64::MIN / 2) carried every
        // later timestamp out of range
        let mut target = ts.saturating_add(self.origin).max(first_abs);
        if let Some(d) = self.duration_ticks {
            target = target.min(first_abs.saturating_add(d));
        }
        let len = self.w.len().ok_or_else(|| invalid("a transport stream of unknown length can't be searched"))?;
        let dur = self.duration_ticks.unwrap_or(0).max(1);
        let span = len.saturating_sub(self.first_pos).max(1);
        // bytes per tick, for aiming
        let rate = |ticks: i64| -> u64 { (ticks.max(0) as u128 * span as u128 / dur as u128) as u64 };
        let end_abs = first_abs + dur;
        let _ = end_abs;
        let mut lo = (self.first_pos, first_abs);
        let mut hi: Option<(u64, i64)> = None;
        // aim a little early, then narrow the bracket by interpolation
        let aim = target.saturating_sub(90_000);
        let mut p = self.first_pos + rate(aim - first_abs).min(span.saturating_sub(1));
        for _ in 0..24 {
            let found = self.probe_ts(p, pid, first_abs, 2 << 20);
            match found {
                Some((at, t)) if t <= aim => {
                    if at > lo.0 {
                        lo = (at, t);
                    }
                }
                Some((at, t)) => hi = Some((at, t)),
                None => hi = Some((p.min(len), i64::MAX)),
            }
            let (hp, ht) = hi.unwrap_or((len, first_abs + dur));
            if hp.saturating_sub(lo.0) <= 256 << 10 {
                break;
            }
            // interpolate inside the bracket
            let np = if ht == i64::MAX || ht <= lo.1 {
                lo.0 + (hp - lo.0) / 2
            } else {
                let frac = (aim - lo.1) as f64 / (ht - lo.1) as f64;
                lo.0 + (((hp - lo.0) as f64) * frac.clamp(0.05, 0.95)) as u64
            };
            if np <= lo.0 || np >= hp {
                break;
            }
            p = np;
        }
        // from the low end of the bracket, back off until a sync packet at or before the target
        let mut start = lo.0;
        let mut back = 1u64 << 20;
        loop {
            let ScanResult::Done(best, _first) = self.scan_sync(start, track, video, target, mode)?;
            match best {
                Some((pos, pts)) => {
                    self.reset_to(pos, Some(pts));
                    return Ok(pts - self.origin);
                }
                None if start <= self.first_pos => {
                    // before the first sync sample in the file: take that one
                    let ScanResult::Done(first, _) =
                        self.scan_sync(self.first_pos, track, video, first_abs, SeekMode::SyncAfter)?;
                    return match first {
                        Some((pos, pts)) => {
                            self.reset_to(pos, Some(pts));
                            Ok(pts - self.origin)
                        }
                        None => Err(invalid("no sync sample to seek to")),
                    };
                }
                None => {
                    start = self.align(start.saturating_sub(back).max(self.first_pos));
                    back *= 2;
                }
            }
        }
    }

    fn metadata(&self) -> Metadata {
        Metadata::default()
    }

    fn warnings(&self) -> Vec<String> {
        self.warnings.clone()
    }
}
