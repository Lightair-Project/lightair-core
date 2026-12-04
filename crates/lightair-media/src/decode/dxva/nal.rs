//! NAL units: split out of length-prefixed packets (MP4, Matroska, and MPEG-TS as Lightair's
//! demuxer hands it on) or Annex B byte streams, and read as RBSP.

use crate::headers::bits::{BitReader, unescape_rbsp};

/// How a track's packets carry their NAL units.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Framing {
    /// Each unit after a big-endian length of this many bytes (1, 2 or 4).
    Length(u8),
    /// Annex B start codes.
    AnnexB,
}

/// The NAL units of one packet. Units cut short by a damaged packet end the list.
pub fn units(data: &[u8], framing: Framing) -> Vec<&[u8]> {
    match framing {
        Framing::Length(n) => {
            let n = n as usize;
            let mut out = Vec::new();
            let mut at = 0;
            while at + n <= data.len() {
                let len = data[at..at + n].iter().fold(0usize, |acc, &b| (acc << 8) | b as usize);
                at += n;
                let Some(unit) = data.get(at..at + len) else { break };
                if !unit.is_empty() {
                    out.push(unit);
                }
                at += len;
            }
            out
        }
        Framing::AnnexB => annex_b(data),
    }
}

/// The units of an Annex B byte stream (start codes of 3 or 4 bytes; trailing zeros dropped).
pub fn annex_b(data: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            starts.push(i + 3);
            i += 3;
        } else {
            i += 1;
        }
    }
    let mut out = Vec::with_capacity(starts.len());
    for (k, &s) in starts.iter().enumerate() {
        let mut end = if k + 1 < starts.len() { starts[k + 1] - 3 } else { data.len() };
        while end > s && data[end - 1] == 0 {
            end -= 1;
        }
        if end > s {
            out.push(&data[s..end]);
        }
    }
    out
}

/// Whether a packet looks like an Annex B stream (starts with a start code).
pub fn looks_annex_b(data: &[u8]) -> bool {
    data.starts_with(&[0, 0, 1]) || data.starts_with(&[0, 0, 0, 1])
}

/// A NAL unit's payload as RBSP (emulation prevention removed), after `header` bytes.
///
/// Only the first `limit` bytes of the unit are unescaped when given: enough for a slice header
/// without copying the whole slice.
pub fn rbsp(unit: &[u8], header: usize, limit: Option<usize>) -> Vec<u8> {
    let end = limit.map_or(unit.len(), |l| l.min(unit.len()));
    unescape_rbsp(unit.get(header..end).unwrap_or(&[]))
}

/// Whether there is more RBSP data before the trailing bits (`more_rbsp_data()`): any bit set
/// after the reader's position other than the last set bit of the payload.
pub fn more_rbsp_data(r: &BitReader, data: &[u8]) -> bool {
    let Some(last) = data.iter().rposition(|&b| b != 0) else {
        return false;
    };
    let stop_bit = last * 8 + 7 - data[last].trailing_zeros() as usize;
    r.position() < stop_bit
}
