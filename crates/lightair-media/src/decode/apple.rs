//! VideoToolbox and AudioToolbox decoders (macOS, iOS). (Being written.)

use crate::decode::{AudioDecoder, VideoDecoder, VideoOptions};
use crate::packet::Track;
use crate::{Error, Result};

/// A retained IOSurface-backed `CVPixelBuffer` from the decoder. (Being written.)
#[derive(Debug, Clone)]
pub struct PixelBufferRef {
    _private: (),
}

pub fn video_decoder(track: &Track, _options: VideoOptions) -> Result<Box<dyn VideoDecoder>> {
    Err(Error::NoDecoder(track.codec.name()))
}

pub fn audio_decoder(track: &Track) -> Result<Box<dyn AudioDecoder>> {
    Err(Error::NoDecoder(track.codec.name()))
}
