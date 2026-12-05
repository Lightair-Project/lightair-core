//! Lightair's media reading, written from the formats' specifications.
//!
//! - [`time`]: timebases and integer timestamps.
//! - [`packet`]: tracks and packets, the one model every demuxer and decoder shares.
//! - [`sniff`]: what a file is, by its content.
//! - [`demux`]: MP4/MOV, Matroska/WebM, Ogg, MPEG-TS and audio files.
//! - [`decode`]: the platform's decoders (VideoToolbox and AudioToolbox, Media Foundation),
//!   software decoders where a platform has none.
//! - [`reader`]: frame-exact seeking, caching, pacing and look-ahead over a demuxer and decoders.
//! - [`still`]: still pictures.
//! - [`probe`]: what a file holds, in milliseconds instead of a program start.
//!
//! Nothing here is ported or translated from other projects' GPL or LGPL code: every format is
//! read from its public specification.

pub mod decode;
pub mod demux;
pub mod headers;
#[cfg(feature = "net")]
pub mod net;
pub mod packet;
pub mod probe;
pub mod reader;
pub mod sniff;
#[cfg(feature = "stills")]
pub mod still;
pub mod time;

pub use demux::{Demuxer, SeekMode, Source};
pub use packet::{Codec, Color, Colour, Packet, Rotation, Track, TrackKind};
pub use probe::{MediaInfo, probe};
pub use sniff::Format;
pub use time::{Rational, Timebase};

/// What can go wrong reading media.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Io(#[from] std::io::Error),
    /// A format Lightair recognises and doesn't read (AVI, Windows Media, Flash video…), or
    /// doesn't recognise at all.
    #[error("Lightair can't read {} files", .0.name())]
    Unsupported(sniff::Format),
    /// No decoder on this computer for the codec (named).
    #[error("Lightair can't decode {0} on this computer")]
    NoDecoder(String),
    /// Damaged or invalid data, with what was wrong.
    #[error("damaged file: {0}")]
    Invalid(String),
    /// A platform decoder failed (an `OSStatus` on Apple platforms, an `HRESULT` on Windows).
    #[error("{what} (status {status})")]
    Platform { what: &'static str, status: i32 },
}

pub type Result<T> = std::result::Result<T, Error>;
