//! Why a file can't be read: what the Editor tells the person when a file won't open (a format
//! Lightair doesn't read, a codec nothing on this computer decodes, a damaged file, a file that
//! isn't there).
//!
//! [`check`] asks the backend the app reads media through whether it reads the file (its
//! contents and, for a video, its first picture); [`cause_of`] finds the reason from Lightair's
//! own reader, whichever backend failed.

use std::path::Path;

use lightair_media::decode::{self, VideoOptions};
use lightair_media::{Error, reader};

pub use lightair_media::Format;

/// Why a file can't be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Cause {
    /// The file isn't there.
    Missing,
    /// A format Lightair doesn't read (or doesn't recognise: [`Format::Unknown`]).
    Format(Format),
    /// A codec with no decoder on this computer (named: "HEVC", "AC-3"…).
    Codec(String),
    /// Damaged data (what was wrong).
    Damaged(String),
    /// Something else (what went wrong).
    Other(String),
}

/// Whether the file reads through the app's backend: `Err` with the reason when it doesn't.
pub fn check(path: &Path) -> Result<(), Cause> {
    if !path.exists() {
        return Err(Cause::Missing);
    }
    let backend = crate::media::backend();
    let c = backend.contents(path).map_err(|_| cause_of(path))?;
    if c.video && !c.still && backend.frame_at(path, 0, (64, 36)).is_err() {
        return Err(cause_of(path));
    }
    Ok(())
}

/// The reason Lightair's own reader gives for a file it can't read.
pub fn cause_of(path: &Path) -> Cause {
    if !path.exists() {
        return Cause::Missing;
    }
    let media = match reader::open(path) {
        Ok(m) => m,
        Err(Error::Unsupported(f)) => return Cause::Format(f),
        Err(Error::NoDecoder(c)) => return Cause::Codec(c),
        Err(Error::Invalid(m)) => return Cause::Damaged(m),
        Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => return Cause::Missing,
        Err(e) => return Cause::Other(e.to_string()),
    };
    if let Some(t) = media.video_track()
        && let Err(Error::NoDecoder(c)) = decode::video_decoder(t, VideoOptions { gpu: false, keep_depth: false })
    {
        return Cause::Codec(c);
    }
    for t in media.audio_tracks() {
        if let Err(Error::NoDecoder(c)) = decode::audio_decoder(t) {
            return Cause::Codec(c);
        }
    }
    Cause::Other("nothing in it could be read".into())
}
