//! RTP payloads back into access units, from their RFCs: H.264 (RFC 6184: single NAL units,
//! STAP-A, FU-A), HEVC (RFC 7798: single NAL units, aggregation packets, fragmentation units),
//! AAC (RFC 3640 `mpeg4-generic`: AU headers, fragmented access units), Opus (RFC 7587); and
//! RTCP sender reports (RFC 3550 §6.4.1) for their wall-clock times.
//!
//! A lost packet (a gap in the sequence numbers) drops the picture it was part of and every
//! picture after it until the next keyframe, so a decoder is never fed a broken reference.

use std::collections::VecDeque;

use bytes::Bytes;

use super::live::Unwrap;

/// One RTP packet (RFC 3550 §5.1).
pub(crate) struct Rtp<'a> {
    pub marker: bool,
    pub seq: u16,
    pub ts: u32,
    pub ssrc: u32,
    pub payload: &'a [u8],
}

impl<'a> Rtp<'a> {
    pub fn parse(d: &'a [u8]) -> Option<Rtp<'a>> {
        let (seq, payload) = super::udp::rtp_payload(d)?;
        Some(Rtp {
            marker: d[1] & 0x80 != 0,
            seq,
            ts: u32::from_be_bytes([d[4], d[5], d[6], d[7]]),
            ssrc: u32::from_be_bytes([d[8], d[9], d[10], d[11]]),
            payload,
        })
    }
}

/// A sender report's sender, wall-clock time (NTP, in nanoseconds since 1900) and the RTP time
/// that goes with it.
pub(crate) struct SenderReport {
    pub ssrc: u32,
    pub ntp_ns: i128,
    pub rtp: u32,
}

/// The sender reports in a compound RTCP packet.
pub(crate) fn sender_reports(mut d: &[u8]) -> Vec<SenderReport> {
    let mut out = Vec::new();
    while d.len() >= 4 {
        let len = (u16::from_be_bytes([d[2], d[3]]) as usize + 1) * 4;
        if d[0] >> 6 != 2 || len > d.len() {
            break;
        }
        if d[1] == 200 && len >= 28 {
            let secs = u32::from_be_bytes([d[8], d[9], d[10], d[11]]) as i128;
            let frac = u32::from_be_bytes([d[12], d[13], d[14], d[15]]) as i128;
            out.push(SenderReport {
                ssrc: u32::from_be_bytes([d[4], d[5], d[6], d[7]]),
                ntp_ns: secs * 1_000_000_000 + ((frac * 1_000_000_000) >> 32),
                rtp: u32::from_be_bytes([d[16], d[17], d[18], d[19]]),
            });
        }
        d = &d[len..];
    }
    out
}

/// What a payload format carries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Format {
    H264,
    Hevc,
    /// `mpeg4-generic` AAC: bits in each AU header's size, index and index delta; samples per
    /// access unit.
    Aac {
        size_len: u8,
        index_len: u8,
        delta_len: u8,
        frame: u32,
    },
    Opus,
}

/// An access unit put back together: its RTP time (extended), the data (length-prefixed NAL
/// units for video, one raw frame for audio), whether it decodes on its own.
pub(crate) struct Unit {
    pub ts: i64,
    pub data: Bytes,
    pub key: bool,
}

/// One track's depacketiser.
pub(crate) struct Depacketizer {
    format: Format,
    pub unwrap: Unwrap,
    next_seq: Option<u16>,
    /// Pictures are dropped until a keyframe (at the start, after a loss).
    need_key: bool,
    au_ts: Option<i64>,
    /// The access unit so far: four-byte lengths and NAL units.
    au: Vec<u8>,
    au_broken: bool,
    fu: Option<Vec<u8>>,
    aac_frag: Option<(i64, Vec<u8>, usize)>,
    /// The latest parameter sets seen in band (H.264: SPS, PPS; HEVC: VPS, SPS, PPS).
    pub vps: Option<Vec<u8>>,
    pub sps: Option<Vec<u8>>,
    pub pps: Option<Vec<u8>>,
    pub out: VecDeque<Unit>,
    pub lost: u64,
}

impl Depacketizer {
    pub fn new(format: Format) -> Depacketizer {
        Depacketizer {
            format,
            unwrap: Unwrap::default(),
            next_seq: None,
            need_key: true,
            au_ts: None,
            au: Vec::new(),
            au_broken: false,
            fu: None,
            aac_frag: None,
            vps: None,
            sps: None,
            pps: None,
            out: VecDeque::new(),
            lost: 0,
        }
    }

    fn video(&self) -> bool {
        matches!(self.format, Format::H264 | Format::Hevc)
    }

    pub fn push(&mut self, p: &Rtp) {
        if let Some(want) = self.next_seq {
            let ahead = p.seq.wrapping_sub(want);
            if ahead > 0x8000 {
                return; // late or repeated
            }
            if ahead != 0 {
                self.lost += ahead as u64;
                self.loss();
            }
        }
        self.next_seq = Some(p.seq.wrapping_add(1));
        let ts = self.unwrap.next(p.ts as u64, 32);
        match self.format {
            Format::H264 | Format::Hevc => self.push_video(ts, p),
            Format::Aac { .. } => self.push_aac(ts, p),
            Format::Opus => {
                if !p.payload.is_empty() {
                    self.out.push_back(Unit { ts, data: Bytes::copy_from_slice(p.payload), key: true });
                }
            }
        }
    }

    fn loss(&mut self) {
        if self.video() {
            self.au_broken = true;
            self.fu = None;
            self.need_key = true;
        } else {
            self.aac_frag = None;
        }
    }

    fn nal(&mut self, nal: &[u8]) {
        if nal.is_empty() {
            return;
        }
        let hevc = self.format == Format::Hevc;
        let t = if hevc { (nal[0] >> 1) & 0x3f } else { nal[0] & 0x1f };
        match (hevc, t) {
            (false, 9) | (true, 35) => return, // access unit delimiters
            (true, 32) => self.vps = Some(nal.to_vec()),
            (false, 7) | (true, 33) => self.sps = Some(nal.to_vec()),
            (false, 8) | (true, 34) => self.pps = Some(nal.to_vec()),
            _ => {}
        }
        self.au.extend_from_slice(&(nal.len() as u32).to_be_bytes());
        self.au.extend_from_slice(nal);
    }

    fn finish_au(&mut self) {
        let Some(ts) = self.au_ts.take() else { return };
        let data = std::mem::take(&mut self.au);
        let broken = std::mem::replace(&mut self.au_broken, false);
        if data.is_empty() || broken {
            return;
        }
        let codec = if self.format == Format::Hevc { crate::Codec::Hevc } else { crate::Codec::H264 };
        let key = super::live::is_keyframe(&codec, &data);
        if self.need_key && !key {
            return;
        }
        self.need_key = false;
        self.out.push_back(Unit { ts, data: Bytes::from(data), key });
    }

    fn push_video(&mut self, ts: i64, p: &Rtp) {
        if self.au_ts.is_some_and(|t| t != ts) {
            self.finish_au();
        }
        self.au_ts = Some(ts);
        let d = p.payload;
        let hevc = self.format == Format::Hevc;
        let head = if hevc { 2 } else { 1 };
        if d.len() < head + 1 {
            return;
        }
        let t = if hevc { (d[0] >> 1) & 0x3f } else { d[0] & 0x1f };
        match (hevc, t) {
            // aggregation: (STAP-A) | (AP): 16-bit sizes and NAL units
            (false, 24) | (true, 48) => {
                let mut i = head;
                while i + 2 <= d.len() {
                    let n = u16::from_be_bytes([d[i], d[i + 1]]) as usize;
                    let Some(nal) = d.get(i + 2..i + 2 + n) else { break };
                    self.nal(nal);
                    i += 2 + n;
                }
            }
            // fragmentation: (FU-A) | (FU)
            (false, 28) | (true, 49) => {
                let fh = d[head];
                let (start, end, ty) = (fh & 0x80 != 0, fh & 0x40 != 0, fh & if hevc { 0x3f } else { 0x1f });
                let body = &d[head + 1..];
                if start {
                    let mut nal = if hevc { vec![(d[0] & 0x81) | (ty << 1), d[1]] } else { vec![(d[0] & 0xe0) | ty] };
                    nal.extend_from_slice(body);
                    self.fu = Some(nal);
                } else if let Some(f) = self.fu.as_mut() {
                    f.extend_from_slice(body);
                } else {
                    // the start was lost
                    self.au_broken = true;
                }
                if end && let Some(nal) = self.fu.take() {
                    self.nal(&nal);
                }
            }
            (false, 1..=23) | (true, 0..=47) => self.nal(d),
            _ => {}
        }
        if p.marker {
            self.finish_au();
        }
    }

    fn push_aac(&mut self, ts: i64, p: &Rtp) {
        let Format::Aac { size_len, index_len, delta_len, frame } = self.format else { return };
        let d = p.payload;
        if d.len() < 2 || size_len == 0 {
            return;
        }
        let header_bits = u16::from_be_bytes([d[0], d[1]]) as usize;
        let header_bytes = header_bits.div_ceil(8);
        let Some(headers) = d.get(2..2 + header_bytes) else { return };
        let mut data = &d[2 + header_bytes..];
        let mut bits = crate::headers::bits::BitReader::new(headers);
        let mut sizes = Vec::new();
        let mut read = 0usize;
        let mut first = true;
        while read + size_len as usize <= header_bits {
            let Some(size) = bits.bits(size_len as u32) else { break };
            let skip = if first { index_len } else { delta_len } as u32;
            if skip > 0 && bits.bits(skip).is_none() {
                break;
            }
            read += size_len as usize + skip as usize;
            first = false;
            sizes.push(size as usize);
        }
        // one access unit spread over several packets (the same time, the last one marked)
        if sizes.len() == 1 && (sizes[0] > data.len() || self.aac_frag.as_ref().is_some_and(|f| f.0 == ts)) {
            let f = self.aac_frag.get_or_insert_with(|| (ts, Vec::new(), sizes[0]));
            if f.0 != ts {
                *f = (ts, Vec::new(), sizes[0]);
            }
            f.1.extend_from_slice(data);
            if p.marker || f.1.len() >= f.2 {
                let (ts, mut buf, size) = self.aac_frag.take().expect("there");
                if buf.len() >= size {
                    buf.truncate(size);
                    self.out.push_back(Unit { ts, data: Bytes::from(buf), key: true });
                }
            }
            return;
        }
        self.aac_frag = None;
        for (i, size) in sizes.into_iter().enumerate() {
            if size > data.len() {
                break;
            }
            self.out.push_back(Unit {
                ts: ts + i as i64 * frame as i64,
                data: Bytes::copy_from_slice(&data[..size]),
                key: true,
            });
            data = &data[size..];
        }
    }
}
