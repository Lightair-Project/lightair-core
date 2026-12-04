//! VideoToolbox and AudioToolbox decoders (macOS, iOS).
//!
//! - [`PixelBufferRef`]: a decoded picture, an IOSurface-backed `CVPixelBuffer` handed on with
//!   no copy.
//! - Video: H.264, HEVC (8/10-bit, with alpha), ProRes 422 and 4444, VP9, AV1 where the
//!   hardware has it, MPEG-2, MPEG-4 Part 2 and Motion JPEG through a decompression session.
//! - Sound: AAC (LC, HE-AAC v1/v2), ALAC, and AC-3/E-AC-3 where the system has them, through
//!   an `AudioConverter`.

mod audio;
mod pixel;
mod video;

pub use audio::AppleAudioDecoder;
pub use pixel::PixelBufferRef;
pub use video::AppleVideoDecoder;

use crate::Result;
use crate::decode::{AudioDecoder, VideoDecoder, VideoOptions};
use crate::packet::Track;

/// A VideoToolbox decoder for the track, or [`crate::Error::NoDecoder`] when the system has none
/// for its codec (the dispatch then tries a software decoder).
pub fn video_decoder(track: &Track, options: VideoOptions) -> Result<Box<dyn VideoDecoder>> {
    video::open(track, options)
}

/// An AudioToolbox decoder for the track, or [`crate::Error::NoDecoder`].
pub fn audio_decoder(track: &Track) -> Result<Box<dyn AudioDecoder>> {
    audio::open(track)
}
