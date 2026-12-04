//! What a file holds, read in-process: its format, tracks and length (what `ffprobe` was run
//! for).

use std::path::Path;

use crate::demux;
use crate::packet::Track;
use crate::sniff::Format;
use crate::{Result, still};

/// A file's format, tracks and length.
#[derive(Debug, Clone, PartialEq)]
pub struct MediaInfo {
    pub format: Format,
    /// The whole file's length in nanoseconds (0 for a still).
    pub duration_ns: i64,
    pub tracks: Vec<Track>,
    /// A still picture's size (`None` for timed media).
    pub still: Option<(u32, u32)>,
    pub metadata: demux::Metadata,
    pub warnings: Vec<String>,
}

/// Reads what a file holds.
pub fn probe(path: &Path) -> Result<MediaInfo> {
    let _ = still::NOTHING_YET;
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
