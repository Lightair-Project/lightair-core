//! Inputs the tests build themselves: boxes, EBML elements, transport stream packets, Ogg
//! pages and parameter sets, written byte by byte from the formats' specifications.

#![allow(dead_code)]

use std::io::{Cursor, Read, Seek, SeekFrom};
use std::sync::{Arc, Mutex};

use lightair_media::{Demuxer, Packet, Source};

pub mod audio;
pub mod bits;
pub mod ebml;
pub mod mp4;
pub mod ogg;
pub mod ts;

/// A file in `tests/media/fixtures`: the few made with FFmpeg's encoders where the behaviour
/// is how a file from FFmpeg reads (each test says how its file was made).
pub fn fixture(name: &str) -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/media/fixtures").join(name)
}

/// A demuxer over bytes held in memory.
pub fn open(bytes: Vec<u8>) -> Box<dyn Demuxer> {
    lightair_media::demux::open_source(Box::new(Cursor::new(bytes))).expect("the file opens")
}

/// Every packet a demuxer gives, in the order it gives them.
pub fn read_all(d: &mut dyn Demuxer) -> Vec<Packet> {
    let mut out = Vec::new();
    while let Some(p) = d.read().expect("reading never fails on these files") {
        out.push(p);
    }
    out
}

/// The packets of one track.
pub fn of_track(packets: &[Packet], track: usize) -> Vec<&Packet> {
    packets.iter().filter(|p| p.track == track).collect()
}

/// A file that keeps growing while it is read, as a recording still being written does.
#[derive(Clone)]
pub struct Growing {
    bytes: Arc<Mutex<Vec<u8>>>,
    pos: u64,
}

impl Growing {
    pub fn new(bytes: Vec<u8>) -> Growing {
        Growing { bytes: Arc::new(Mutex::new(bytes)), pos: 0 }
    }

    /// Another handle onto the same bytes, to add to them with.
    pub fn writer(&self) -> Growing {
        self.clone()
    }

    pub fn append(&self, more: &[u8]) {
        self.bytes.lock().unwrap().extend_from_slice(more);
    }
}

impl Read for Growing {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let b = self.bytes.lock().unwrap();
        let start = (self.pos as usize).min(b.len());
        let n = buf.len().min(b.len() - start);
        buf[..n].copy_from_slice(&b[start..start + n]);
        self.pos += n as u64;
        Ok(n)
    }
}

impl Seek for Growing {
    fn seek(&mut self, to: SeekFrom) -> std::io::Result<u64> {
        let len = self.bytes.lock().unwrap().len() as i64;
        let p = match to {
            SeekFrom::Start(p) => p as i64,
            SeekFrom::End(d) => len + d,
            SeekFrom::Current(d) => self.pos as i64 + d,
        };
        self.pos = p.max(0) as u64;
        Ok(self.pos)
    }
}

impl Source for Growing {
    fn len(&self) -> Option<u64> {
        Some(self.bytes.lock().unwrap().len() as u64)
    }
}
