//! Media Foundation decoder MFTs on the engine's Direct3D 11 device (Windows). (Being written.)

use crate::decode::{AudioDecoder, VideoDecoder, VideoOptions};
use crate::packet::Track;
use crate::{Error, Result};

/// A texture on the engine's Direct3D 11 device. (Being written.)
#[derive(Debug, Clone)]
pub struct TextureRef {
    _private: (),
}

pub fn video_decoder(track: &Track, _options: VideoOptions) -> Result<Box<dyn VideoDecoder>> {
    Err(Error::NoDecoder(track.codec.name()))
}

pub fn audio_decoder(track: &Track) -> Result<Box<dyn AudioDecoder>> {
    Err(Error::NoDecoder(track.codec.name()))
}
