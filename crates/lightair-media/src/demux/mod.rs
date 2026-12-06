//! Demuxers: a file's tracks and its packets in file order, and seeking to a sync sample.
//!
//! Each format has its own module; [`open`] picks one by the file's first bytes
//! ([`crate::sniff`]), never by its extension.

use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::Path;

use crate::packet::{Packet, Track};
use crate::sniff::{Format, sniff_source};
use crate::{Error, Result};

#[cfg(feature = "soft-audio")]
pub mod audio;
pub(crate) mod conf;
pub(crate) mod io;
pub mod mkv;
pub mod mp4;
pub mod ogg;
pub mod ts;

/// Where a demuxer reads from: a file, a buffer, later an HTTP resource read with range
/// requests.
#[allow(clippy::len_without_is_empty)] // a length that may be unknown, not a collection
pub trait Source: Read + Seek + Send {
    /// Its length in bytes, when known (a file; not a live stream).
    fn len(&self) -> Option<u64>;
}

impl Source for BufReader<File> {
    fn len(&self) -> Option<u64> {
        self.get_ref().metadata().ok().map(|m| m.len())
    }
}

impl Source for std::io::Cursor<Vec<u8>> {
    fn len(&self) -> Option<u64> {
        Some(self.get_ref().len() as u64)
    }
}

impl Source for std::io::Cursor<bytes::Bytes> {
    fn len(&self) -> Option<u64> {
        Some(self.get_ref().len() as u64)
    }
}

impl Source for std::io::Cursor<&'static [u8]> {
    fn len(&self) -> Option<u64> {
        Some(self.get_ref().len() as u64)
    }
}

/// Opens a file for reading (buffered). A path of the form `/proc/self/fd/N` (Unix) is read
/// through that open descriptor: a file another app lends this one (Android's content providers)
/// can't be opened again by path.
pub fn open_file(path: &Path) -> Result<Box<dyn Source>> {
    #[cfg(unix)]
    if let Some(file) = lent::open(path)? {
        return Ok(Box::new(BufReader::with_capacity(256 << 10, file)));
    }
    Ok(Box::new(BufReader::with_capacity(256 << 10, File::open(path)?)))
}

/// Files lent as open descriptors (`/proc/self/fd/N`).
#[cfg(unix)]
pub(crate) mod lent {
    use std::fs::File;
    use std::io::{self, Read, Seek, SeekFrom};
    use std::os::fd::{BorrowedFd, RawFd};
    use std::os::unix::fs::FileExt;
    use std::path::Path;

    /// The descriptor a `/proc/self/fd/N` path names.
    fn fd_of(path: &Path) -> Option<RawFd> {
        path.to_str()?.strip_prefix("/proc/self/fd/")?.parse().ok().filter(|fd: &RawFd| *fd >= 0)
    }

    /// A copy of the descriptor `path` names, `None` for any other path.
    pub(crate) fn file(path: &Path) -> io::Result<Option<File>> {
        let Some(fd) = fd_of(path) else { return Ok(None) };
        // SAFETY: the caller keeps the descriptor open for the call; the copy is this one's own
        let owned = unsafe { BorrowedFd::borrow_raw(fd) }.try_clone_to_owned()?;
        Ok(Some(File::from(owned)))
    }

    /// The file as a reader of its own: positioned reads, so readers of copies of one descriptor
    /// (which share its offset) don't move each other.
    pub(crate) struct Positioned {
        file: File,
        at: u64,
        len: Option<u64>,
    }

    pub(crate) fn open(path: &Path) -> io::Result<Option<Positioned>> {
        let Some(file) = file(path)? else { return Ok(None) };
        let len = file.metadata().ok().map(|m| m.len());
        Ok(Some(Positioned { file, at: 0, len }))
    }

    impl Read for Positioned {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let n = self.file.read_at(buf, self.at)?;
            self.at += n as u64;
            Ok(n)
        }
    }

    impl Seek for Positioned {
        fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
            let to = match pos {
                SeekFrom::Start(n) => Some(n),
                SeekFrom::Current(d) => self.at.checked_add_signed(d),
                SeekFrom::End(d) => self.len.and_then(|l| l.checked_add_signed(d)),
            };
            self.at = to.ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "seek out of the file"))?;
            Ok(self.at)
        }
    }

    impl super::Source for std::io::BufReader<Positioned> {
        fn len(&self) -> Option<u64> {
            self.get_ref().len
        }
    }
}

/// How [`Demuxer::seek`] lands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SeekMode {
    /// On the last sync sample at or before the time (decode forward from there to the exact
    /// frame).
    SyncBefore,
    /// On the first sync sample at or after the time.
    SyncAfter,
}

/// A file's tracks and packets.
pub trait Demuxer: Send {
    /// The container format.
    fn format(&self) -> Format;

    /// Every track, in the file's order; [`crate::packet::Packet::track`] indexes this.
    fn tracks(&self) -> &[Track];

    /// The whole file's presentation length in nanoseconds (the longest track, edits applied),
    /// when known.
    fn duration_ns(&self) -> Option<i64>;

    /// Only these tracks' packets come out of [`Demuxer::read`] from now on (all of them by
    /// default). Lets a demuxer with an index skip the others' bytes.
    fn select(&mut self, tracks: &[usize]);

    /// The next packet of a selected track in file (decode) order; `None` at the end.
    fn read(&mut self) -> Result<Option<Packet>>;

    /// Positions every selected track so the next packets read start at a sync sample of
    /// `track` for presentation time `ts` (in that track's timebase), by `mode`. Returns the
    /// sync sample's `pts`. Other selected tracks resume from the same point in the file.
    fn seek(&mut self, track: usize, ts: i64, mode: SeekMode) -> Result<i64>;

    /// File-level names and values: title, artist, encoder, creation time, chapters.
    fn metadata(&self) -> Metadata {
        Metadata::default()
    }

    /// Problems found and worked around while reading (a missing index rebuilt, a damaged
    /// stretch skipped): shown as "this file is damaged, showing what could be read".
    fn warnings(&self) -> Vec<String> {
        Vec::new()
    }
}

/// File-level metadata.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Metadata {
    pub title: Option<String>,
    pub artist: Option<String>,
    pub encoder: Option<String>,
    /// Creation time as the file states it (ISO 8601 when the container gives a date).
    pub created: Option<String>,
    /// Chapters: start in nanoseconds and title.
    pub chapters: Vec<(i64, String)>,
}

/// Opens the demuxer for a file, by its content.
pub fn open(path: &Path) -> Result<Box<dyn Demuxer>> {
    open_source(open_file(path)?)
}

/// Opens the demuxer for a source, by its content.
pub fn open_source(mut src: Box<dyn Source>) -> Result<Box<dyn Demuxer>> {
    let format = sniff_source(&mut *src)?;
    src.seek(SeekFrom::Start(0))?;
    match format {
        Format::Mp4 | Format::Mov => mp4::Mp4Demuxer::open(src, format).map(|d| Box::new(d) as Box<dyn Demuxer>),
        Format::Matroska | Format::WebM => mkv::open(src, format),
        Format::Ogg => ogg::open(src),
        Format::MpegTs => ts::open(src),
        #[cfg(feature = "soft-audio")]
        Format::Wav | Format::Aiff | Format::Caf | Format::Mp3 | Format::Flac | Format::Adts => {
            audio::open(src, format)
        }
        other => Err(Error::Unsupported(other)),
    }
}
