//! A read window over a [`Source`]: positioned reads with a read-ahead buffer that grows while
//! reading is sequential and shrinks back after a jump, so skipping through a file costs a
//! small read per stop instead of a big one. Shared by the demuxers that walk a file by
//! element or page (Matroska, Ogg, MPEG-TS).

use std::io::{self, SeekFrom};

use bytes::Bytes;

use super::Source;

/// The largest single read of data a demuxer asks for (a corrupt size never allocates more).
pub(crate) const MAX_READ: usize = 1 << 30;

const FIRST_CHUNK: usize = 8 << 10;
const MAX_CHUNK: usize = 256 << 10;

pub(crate) struct Window {
    src: Box<dyn Source>,
    buf: Vec<u8>,
    /// The file offset of `buf[0]`.
    start: u64,
    pos: u64,
    len: Option<u64>,
    chunk: usize,
    /// Whether the source is positioned right after `buf`.
    synced: bool,
}

fn eof() -> io::Error {
    io::Error::new(io::ErrorKind::UnexpectedEof, "unexpected end of file")
}

impl Window {
    pub fn new(src: Box<dyn Source>) -> Window {
        let len = src.len();
        Window { src, buf: Vec::new(), start: 0, pos: 0, len, chunk: FIRST_CHUNK, synced: false }
    }

    pub fn pos(&self) -> u64 {
        self.pos
    }

    /// The source's length when known. A growing file's length is read again each call.
    pub fn len(&self) -> Option<u64> {
        self.src.len().or(self.len)
    }

    /// Bytes from the position to the end, when the length is known.
    pub fn remaining(&self) -> Option<u64> {
        self.len().map(|l| l.saturating_sub(self.pos))
    }

    pub fn seek(&mut self, pos: u64) {
        self.pos = pos;
    }

    fn buffered(&self) -> usize {
        let end = self.start + self.buf.len() as u64;
        if self.pos >= self.start && self.pos <= end { (end - self.pos) as usize } else { 0 }
    }

    /// Makes `n` bytes from the position available if the file has them.
    fn ensure(&mut self, n: usize) -> io::Result<()> {
        let end = self.start + self.buf.len() as u64;
        if self.pos < self.start || self.pos > end {
            self.buf.clear();
            self.start = self.pos;
            self.synced = false;
            self.chunk = FIRST_CHUNK;
        }
        // drop what's behind the position once there's plenty of it
        let behind = (self.pos - self.start) as usize;
        if behind >= (1 << 20) || (behind > 0 && behind > self.buf.len() / 2 && behind >= 64 << 10) {
            self.buf.drain(..behind);
            self.start = self.pos;
        }
        while self.buffered() < n {
            let have = self.buffered();
            if !self.synced {
                self.src.seek(SeekFrom::Start(self.start + self.buf.len() as u64))?;
                self.synced = true;
            }
            let want = (n - have).max(self.chunk).min(16 << 20);
            let old = self.buf.len();
            self.buf.resize(old + want, 0);
            let r = loop {
                match self.src.read(&mut self.buf[old..]) {
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    r => break r,
                }
            };
            let r = match r {
                Ok(r) => r,
                Err(e) => {
                    self.buf.truncate(old);
                    self.synced = false;
                    return Err(e);
                }
            };
            self.buf.truncate(old + r);
            if r == 0 {
                break;
            }
            self.chunk = (self.chunk * 2).min(MAX_CHUNK);
        }
        Ok(())
    }

    /// Up to `n` bytes from the position (fewer at the end of the file), without moving.
    pub fn peek(&mut self, n: usize) -> io::Result<&[u8]> {
        self.ensure(n)?;
        let off = (self.pos - self.start) as usize;
        if off > self.buf.len() {
            return Ok(&[]);
        }
        let end = (off + n).min(self.buf.len());
        Ok(&self.buf[off..end])
    }

    /// `n` bytes as an owned buffer. A size the file can't hold is an error before anything is
    /// allocated; with an unknown length the buffer grows as the bytes arrive.
    pub fn read_vec(&mut self, n: u64) -> io::Result<Vec<u8>> {
        if n > MAX_READ as u64 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "element too large"));
        }
        let n = n as usize;
        if let Some(rem) = self.remaining()
            && (n as u64) > rem
        {
            return Err(eof());
        }
        let mut out = Vec::new();
        if self.len().is_some() {
            out.reserve_exact(n);
        }
        let mut left = n;
        while left > 0 {
            let step = left.min(4 << 20);
            let got = self.peek(step)?;
            if got.is_empty() {
                return Err(eof());
            }
            let take = got.len();
            out.extend_from_slice(got);
            self.pos += take as u64;
            left -= take;
        }
        Ok(out)
    }

    pub fn read_bytes(&mut self, n: u64) -> io::Result<Bytes> {
        self.read_vec(n).map(Bytes::from)
    }
}
