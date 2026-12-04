//! MPEG transport streams written packet by packet: PAT and PMT, PES with 33-bit timestamps.

use std::collections::HashMap;

pub const PMT_PID: u16 = 0x100;
pub const VIDEO_PID: u16 = 0x101;
pub const AUDIO_PID: u16 = 0x102;

/// The MPEG-2 CRC-32 sections end with.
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

fn section(table_id: u8, id: u16, body: &[u8]) -> Vec<u8> {
    let len = 5 + body.len() + 4;
    let mut s = vec![table_id, 0xB0 | (len >> 8) as u8, len as u8];
    s.extend_from_slice(&id.to_be_bytes());
    s.extend_from_slice(&[0xC1, 0, 0]);
    s.extend_from_slice(body);
    let crc = crc32(&s);
    s.extend_from_slice(&crc.to_be_bytes());
    s
}

/// A stream the PMT lists: its type, PID and descriptors.
pub struct Stream {
    pub stream_type: u8,
    pub pid: u16,
    pub descriptors: Vec<u8>,
}

pub fn h264(pid: u16) -> Stream {
    Stream { stream_type: 0x1B, pid, descriptors: vec![] }
}

pub fn aac(pid: u16) -> Stream {
    Stream { stream_type: 0x0F, pid, descriptors: vec![] }
}

fn timestamp(prefix: u8, t: u64) -> [u8; 5] {
    let t = t & ((1 << 33) - 1);
    [
        (prefix << 4) | (((t >> 30) as u8 & 7) << 1) | 1,
        (t >> 22) as u8,
        (((t >> 15) as u8) << 1) | 1,
        (t >> 7) as u8,
        ((t as u8) << 1) | 1,
    ]
}

/// A PES packet's bytes: the header with its timestamps, then the payload.
pub fn pes(stream_id: u8, pts: u64, dts: Option<u64>, payload: &[u8]) -> Vec<u8> {
    let mut h = vec![0, 0, 1, stream_id];
    let mut opt = Vec::new();
    match dts {
        Some(d) if d != pts => {
            opt.extend_from_slice(&timestamp(3, pts));
            opt.extend_from_slice(&timestamp(1, d));
        }
        _ => opt.extend_from_slice(&timestamp(2, pts)),
    }
    let flags = if opt.len() == 10 { 0xC0 } else { 0x80 };
    let total = 3 + opt.len() + payload.len();
    // video PES may say 0 (unbounded); sound states its length
    let len = if stream_id & 0xF0 == 0xE0 || total > 0xFFFF { 0 } else { total };
    h.extend_from_slice(&(len as u16).to_be_bytes());
    h.extend_from_slice(&[0x80, flags, opt.len() as u8]);
    h.extend_from_slice(&opt);
    h.extend_from_slice(payload);
    h
}

pub struct Mux {
    cc: HashMap<u16, u8>,
    pub out: Vec<u8>,
    /// Bytes put before every packet (4 for the 192-byte layout).
    lead: usize,
}

impl Mux {
    pub fn new() -> Mux {
        Mux { cc: HashMap::new(), out: Vec::new(), lead: 0 }
    }

    /// The 192-byte layout: a 4-byte time stamp before each packet.
    pub fn with_lead(mut self, lead: usize) -> Mux {
        self.lead = lead;
        self
    }

    fn packet(&mut self, pid: u16, pusi: bool, payload: &[u8]) {
        let cc = self.cc.entry(pid).or_insert(0);
        let mut p = vec![0u8; self.lead];
        p.extend_from_slice(&[0x47, ((pusi as u8) << 6) | (pid >> 8) as u8, pid as u8]);
        if payload.len() >= 184 {
            p.push(0x10 | *cc);
            p.extend_from_slice(&payload[..184]);
        } else {
            p.push(0x30 | *cc);
            let af = 183 - payload.len();
            p.push(af as u8);
            if af > 0 {
                p.push(0);
                p.extend(std::iter::repeat_n(0xFF, af - 1));
            }
            p.extend_from_slice(payload);
        }
        *cc = (*cc + 1) & 15;
        self.out.extend(p);
    }

    pub fn psi(&mut self, streams: &[Stream]) {
        let mut pat = vec![0u8];
        pat.extend(section(0, 1, &[0, 1, 0xE0 | (PMT_PID >> 8) as u8, PMT_PID as u8]));
        self.packet(0, true, &pat);
        let mut body = vec![0xE0 | (VIDEO_PID >> 8) as u8, VIDEO_PID as u8, 0xF0, 0];
        for s in streams {
            body.push(s.stream_type);
            body.extend_from_slice(&[0xE0 | (s.pid >> 8) as u8, s.pid as u8]);
            body.extend_from_slice(&[0xF0 | (s.descriptors.len() >> 8) as u8, s.descriptors.len() as u8]);
            body.extend_from_slice(&s.descriptors);
        }
        let mut pmt = vec![0u8];
        pmt.extend(section(2, 1, &body));
        self.packet(PMT_PID, true, &pmt);
    }

    /// A PES packet on `pid`, split into transport packets.
    pub fn pes(&mut self, pid: u16, pes: &[u8]) {
        for (i, chunk) in pes.chunks(184).enumerate() {
            self.packet(pid, i == 0, chunk);
        }
    }
}

/// An H.264 access unit in Annex B: an access unit delimiter, the parameter sets for a key frame,
/// and one slice whose first payload byte is `tag`.
pub fn access_unit(key: bool, sps: &[u8], pps: &[u8], tag: u8) -> Vec<u8> {
    let sc = [0, 0, 0, 1];
    let mut v = [&sc[..], &[0x09, 0xF0]].concat();
    if key {
        v.extend_from_slice(&sc);
        v.extend_from_slice(sps);
        v.extend_from_slice(&sc);
        v.extend_from_slice(pps);
    }
    v.extend_from_slice(&sc);
    v.push(if key { 0x65 } else { 0x41 });
    v.extend_from_slice(&[tag, 0x11, 0x22, 0x33]);
    v
}

/// An ADTS frame of AAC-LC at `rate_index` (4: 44.1 kHz), stereo, whose payload is `payload`.
pub fn adts(rate_index: u8, payload: &[u8]) -> Vec<u8> {
    let len = payload.len() + 7;
    let mut h = vec![0xFF, 0xF1, (1 << 6) | (rate_index << 2), (2 << 6) | (len >> 11) as u8];
    h.push((len >> 3) as u8);
    h.push(((len & 7) << 5) as u8 | 0x1F);
    h.push(0xFC);
    h.extend_from_slice(payload);
    h
}
