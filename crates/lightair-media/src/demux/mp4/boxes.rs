//! Reading boxes (QuickTime: atoms) out of bytes already in memory: a big-endian cursor and a
//! child-box iterator. Every read is checked; a box that runs past its parent ends the walk.

/// A big-endian reader over a byte slice.
#[derive(Debug, Clone)]
pub(super) struct Buf<'a> {
    d: &'a [u8],
    p: usize,
}

impl<'a> Buf<'a> {
    pub fn new(d: &'a [u8]) -> Buf<'a> {
        Buf { d, p: 0 }
    }

    pub fn remaining(&self) -> usize {
        self.d.len() - self.p
    }

    pub fn rest(&self) -> &'a [u8] {
        &self.d[self.p..]
    }

    pub fn bytes(&mut self, n: usize) -> Option<&'a [u8]> {
        let end = self.p.checked_add(n)?;
        let s = self.d.get(self.p..end)?;
        self.p = end;
        Some(s)
    }

    pub fn skip(&mut self, n: usize) -> Option<()> {
        self.bytes(n).map(|_| ())
    }

    pub fn u8(&mut self) -> Option<u8> {
        self.bytes(1).map(|b| b[0])
    }

    pub fn u16(&mut self) -> Option<u16> {
        self.bytes(2).map(|b| u16::from_be_bytes([b[0], b[1]]))
    }

    pub fn i16(&mut self) -> Option<i16> {
        self.u16().map(|v| v as i16)
    }

    pub fn u32(&mut self) -> Option<u32> {
        self.bytes(4).map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    }

    pub fn i32(&mut self) -> Option<i32> {
        self.u32().map(|v| v as i32)
    }

    pub fn u64(&mut self) -> Option<u64> {
        self.bytes(8).map(|b| u64::from_be_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]))
    }

    pub fn fourcc(&mut self) -> Option<[u8; 4]> {
        self.bytes(4).map(|b| [b[0], b[1], b[2], b[3]])
    }

    /// A full box's version and flags.
    pub fn version_flags(&mut self) -> Option<(u8, u32)> {
        let v = self.u32()?;
        Some(((v >> 24) as u8, v & 0xff_ffff))
    }
}

/// One box inside a parent's bytes.
#[derive(Debug, Clone, Copy)]
pub(super) struct BoxRef<'a> {
    pub kind: [u8; 4],
    pub body: &'a [u8],
}

/// Iterates the boxes in `d`. Stops at the first malformed or truncated header (a QuickTime
/// 32-bit zero terminator included); a box whose size runs past the end gets what's there.
pub(super) fn children(d: &[u8]) -> Children<'_> {
    Children { d, p: 0 }
}

pub(super) struct Children<'a> {
    d: &'a [u8],
    p: usize,
}

impl<'a> Iterator for Children<'a> {
    type Item = BoxRef<'a>;

    fn next(&mut self) -> Option<BoxRef<'a>> {
        let rest = self.d.get(self.p..)?;
        if rest.len() < 8 {
            return None;
        }
        let size32 = u32::from_be_bytes([rest[0], rest[1], rest[2], rest[3]]) as u64;
        let kind = [rest[4], rest[5], rest[6], rest[7]];
        let (head, size) = match size32 {
            0 => (8u64, rest.len() as u64),
            1 => {
                if rest.len() < 16 {
                    return None;
                }
                let s =
                    u64::from_be_bytes([rest[8], rest[9], rest[10], rest[11], rest[12], rest[13], rest[14], rest[15]]);
                (16, s)
            }
            s => (8, s),
        };
        if size < head {
            return None;
        }
        let end = size.min(rest.len() as u64) as usize;
        self.p += end;
        Some(BoxRef { kind, body: &rest[head as usize..end] })
    }
}

/// The first child of a kind.
pub(super) fn find<'a>(d: &'a [u8], kind: &[u8; 4]) -> Option<&'a [u8]> {
    children(d).find(|b| &b.kind == kind).map(|b| b.body)
}

/// Follows a path of kinds down from `d`.
pub(super) fn path<'a>(d: &'a [u8], kinds: &[&[u8; 4]]) -> Option<&'a [u8]> {
    let mut cur = d;
    for k in kinds {
        cur = find(cur, k)?;
    }
    Some(cur)
}

/// A fourcc as text for messages (`Codec::Unknown`), non-printable bytes escaped.
pub(super) fn fourcc_str(k: [u8; 4]) -> String {
    let mut s = String::with_capacity(4);
    for b in k {
        if (0x20..0x7f).contains(&b) {
            s.push(b as char);
        } else if b == 0xa9 {
            s.push('©');
        } else {
            s.push_str(&format!("\\x{b:02x}"));
        }
    }
    s.trim_end().to_string()
}

/// Whether four bytes look like a box type (printable, or QuickTime's `©` prefix).
pub(super) fn plausible_kind(k: [u8; 4]) -> bool {
    k.iter().enumerate().all(|(i, &b)| (0x20..0x7f).contains(&b) || (i == 0 && b == 0xa9))
}
