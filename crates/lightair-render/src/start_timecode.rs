//! A file's start timecode: where its first frame sits on the camera's clock, read from the
//! timecode track of a QuickTime or MP4 file (`tmcd`). Multicam lines cameras up by it
//! (docs/plans/editor-timeline-extras.md, E2-05).

use std::path::Path;

use serde::{Deserialize, Serialize};

use lightair_media::demux;
use lightair_media::packet::{Codec, TrackKind};

use crate::timecode::Rate;

/// The timecode of a file's first frame (also kept in a medium's facts).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct StartTimecode {
    /// How many frames since midnight on the clock's own count (what the track stores).
    pub frame: u64,
    /// The clock's frames a second (the track's timescale over its frame duration).
    pub fps: f64,
    /// Drop-frame labelling (29.97 and 59.94).
    pub drop: bool,
}

impl StartTimecode {
    /// The time of day it names, in ms.
    pub fn ms(&self) -> u64 {
        (self.frame as f64 / self.fps * 1000.0).round() as u64
    }

    /// As written: "01:00:00:00" (";" before the frames for drop frame).
    pub fn label(&self) -> String {
        Rate::of_fps(self.fps).timecode_of(self.frame, self.drop)
    }
}

/// The start timecode of `path`'s timecode track, if it has one.
pub fn read(path: &Path) -> Option<StartTimecode> {
    let mut d = demux::open(path).ok()?;
    let track = d.tracks().iter().find(|t| t.codec == Codec::Timecode && t.kind == TrackKind::Data)?.clone();
    // reserved (4), flags (4: bit 0 is drop frame), timescale (4), frame duration (4), frames a second (1)
    let c = &track.config;
    if c.len() < 17 {
        return None;
    }
    let flags = u32::from_be_bytes(c[4..8].try_into().ok()?);
    let timescale = u32::from_be_bytes(c[8..12].try_into().ok()?);
    let duration = u32::from_be_bytes(c[12..16].try_into().ok()?);
    if timescale == 0 || duration == 0 {
        return None;
    }
    d.select(&[track.index]);
    let p = d.read().ok()??;
    let frame = u32::from_be_bytes(p.data.get(..4)?.try_into().ok()?) as u64;
    Some(StartTimecode { frame, fps: timescale as f64 / duration as f64, drop: flags & 1 != 0 })
}
