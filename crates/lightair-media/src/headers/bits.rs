//! Reading bit fields, most significant bit first, as every video codec header is written; and
//! removing the emulation-prevention bytes H.264 and HEVC put in their NAL units.
//!
//! Every read past the end returns `None` instead of panicking: headers come from files.

/// Reads bits MSB-first from a byte slice.
#[derive(Debug, Clone)]
pub struct BitReader<'a> {
    data: &'a [u8],
    /// Position in bits.
    pos: usize,
}

impl<'a> BitReader<'a> {
    pub fn new(data: &'a [u8]) -> BitReader<'a> {
        BitReader { data, pos: 0 }
    }

    /// Bits left to read.
    pub fn remaining(&self) -> usize {
        (self.data.len() * 8).saturating_sub(self.pos)
    }

    /// The position in bits.
    pub fn position(&self) -> usize {
        self.pos
    }

    /// One bit.
    pub fn bit(&mut self) -> Option<bool> {
        let byte = *self.data.get(self.pos / 8)?;
        let b = (byte >> (7 - (self.pos % 8))) & 1;
        self.pos += 1;
        Some(b == 1)
    }

    /// `n` bits (0 to 64) as an unsigned number.
    pub fn bits(&mut self, n: u32) -> Option<u64> {
        if n > 64 || self.remaining() < n as usize {
            return None;
        }
        let mut v: u64 = 0;
        let mut left = n;
        while left > 0 {
            let byte = self.data[self.pos / 8];
            let used = (self.pos % 8) as u32;
            let avail = 8 - used;
            let take = avail.min(left);
            let chunk = (byte >> (avail - take)) & ((1u16 << take) - 1) as u8;
            v = (v << take) | chunk as u64;
            self.pos += take as usize;
            left -= take;
        }
        Some(v)
    }

    pub fn u8(&mut self, n: u32) -> Option<u8> {
        self.bits(n.min(8)).map(|v| v as u8)
    }

    pub fn u16(&mut self, n: u32) -> Option<u16> {
        self.bits(n.min(16)).map(|v| v as u16)
    }

    pub fn u32(&mut self, n: u32) -> Option<u32> {
        self.bits(n.min(32)).map(|v| v as u32)
    }

    /// Skips `n` bits.
    pub fn skip(&mut self, n: usize) -> Option<()> {
        if self.remaining() < n {
            return None;
        }
        self.pos += n;
        Some(())
    }

    /// An unsigned Exp-Golomb code (`ue(v)` in H.264 and HEVC), up to 32 leading zeros.
    pub fn ue(&mut self) -> Option<u32> {
        let mut zeros = 0u32;
        while !self.bit()? {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        if zeros == 0 {
            return Some(0);
        }
        let rest = self.bits(zeros)?;
        let v = (1u64 << zeros) - 1 + rest;
        u32::try_from(v).ok()
    }

    /// A signed Exp-Golomb code (`se(v)`).
    pub fn se(&mut self) -> Option<i32> {
        let k = self.ue()? as i64;
        let v = if k % 2 == 1 { (k + 1) / 2 } else { -(k / 2) };
        Some(v as i32)
    }

    /// AV1's `uvlc()`.
    pub fn uvlc(&mut self) -> Option<u32> {
        let mut zeros = 0u32;
        while !self.bit()? {
            zeros += 1;
            if zeros >= 32 {
                return Some(u32::MAX);
            }
        }
        if zeros == 0 {
            return Some(0);
        }
        let rest = self.bits(zeros)?;
        Some(((1u64 << zeros) - 1 + rest).min(u32::MAX as u64) as u32)
    }
}

/// A NAL unit's payload with emulation-prevention bytes removed (`00 00 03` becomes `00 00`).
pub fn unescape_rbsp(nal: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(nal.len());
    let mut zeros = 0;
    for &b in nal {
        if zeros >= 2 && b == 3 {
            zeros = 0;
            continue;
        }
        if b == 0 {
            zeros += 1;
        } else {
            zeros = 0;
        }
        out.push(b);
    }
    out
}

/// AV1's `leb128()`: returns the value and the bytes it took (at most 8).
pub fn leb128(data: &[u8]) -> Option<(u64, usize)> {
    let mut v: u64 = 0;
    for (i, &b) in data.iter().take(8).enumerate() {
        v |= ((b & 0x7f) as u64) << (i * 7);
        if b & 0x80 == 0 {
            return Some((v, i + 1));
        }
    }
    None
}
