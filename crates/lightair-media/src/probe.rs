//! What a file holds, read in-process: its format, tracks and length (what `ffprobe` was run
//! for).
//!
//! Probing reads headers only, never sample data: an MP4 with its `moov` first is read in a
//! couple of small reads; a still's size comes from its header.

use std::path::Path;

use crate::demux;
use crate::packet::{Track, TrackKind};
use crate::sniff::{self, Format};
#[cfg(feature = "stills")]
use crate::still;
use crate::{Error, Result};

/// A file's format, tracks and length.
#[derive(Debug, Clone, PartialEq)]
pub struct MediaInfo {
    pub format: Format,
    /// The whole file's length in nanoseconds (0 for a still).
    pub duration_ns: i64,
    pub tracks: Vec<Track>,
    /// A still picture's size as shown (`None` for timed media).
    pub still: Option<(u32, u32)>,
    pub metadata: demux::Metadata,
    pub warnings: Vec<String>,
}

impl MediaInfo {
    /// The first track of a kind (the default one when the file marks one).
    pub fn first(&self, kind: TrackKind) -> Option<&Track> {
        let mut of_kind = self.tracks.iter().filter(|t| t.kind == kind);
        let first = of_kind.clone().next();
        of_kind.find(|t| t.default).or(first)
    }

    /// Tracks of a kind, in the file's order.
    pub fn of_kind(&self, kind: TrackKind) -> impl Iterator<Item = &Track> {
        self.tracks.iter().filter(move |t| t.kind == kind)
    }
}

/// Reads what a file holds.
pub fn probe(path: &Path) -> Result<MediaInfo> {
    let format = sniff::sniff_file(path)?;
    #[cfg(not(feature = "stills"))]
    if format.is_image() {
        return Err(Error::Unsupported(format));
    }
    #[cfg(feature = "stills")]
    if format.is_image() {
        let info =
            still::probe_still(path).ok_or_else(|| Error::Invalid(format!("unreadable {} picture", format.name())))?;
        return Ok(MediaInfo {
            format: info.format,
            duration_ns: 0,
            tracks: Vec::new(),
            still: Some((info.width, info.height)),
            metadata: demux::Metadata::default(),
            warnings: Vec::new(),
        });
    }
    let d = demux::open(path)?;
    Ok(MediaInfo {
        format: d.format(),
        duration_ns: d.duration_ns().unwrap_or(0),
        tracks: d.tracks().to_vec(),
        still: None,
        metadata: d.metadata(),
        warnings: d.warnings(),
    })
}
