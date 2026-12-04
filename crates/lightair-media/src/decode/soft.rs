//! Software decoders, the same on every platform: audio through symphonia's codecs and Opus,
//! AV1 through rav1d, MJPEG, VP9 through libvpx, ProRes from SMPTE RDD 36. (Being written.)

use crate::decode::{AudioDecoder, VideoDecoder, VideoOptions};
use crate::packet::Track;
use crate::{Error, Result};

pub fn video_decoder(track: &Track, _options: VideoOptions) -> Result<Box<dyn VideoDecoder>> {
    Err(Error::NoDecoder(track.codec.name()))
}

pub fn audio_decoder(track: &Track) -> Result<Box<dyn AudioDecoder>> {
    Err(Error::NoDecoder(track.codec.name()))
}
