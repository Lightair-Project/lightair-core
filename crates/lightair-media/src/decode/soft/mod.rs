//! Software decoders, the same on every platform: audio through symphonia's codecs and Opus,
//! AV1 through rav1d, MJPEG, VP9 through libvpx, ProRes from SMPTE RDD 36.
//!
//! Each decoder lives in its own module; the two functions here pick one by the track's codec.

use crate::decode::{AudioDecoder, VideoDecoder, VideoOptions};
use crate::packet::{Codec, Track};
use crate::{Error, Result};

pub mod audio;
pub mod av1;
pub mod mjpeg;
#[cfg(feature = "prores")]
pub mod prores;
pub mod vp9;

/// A software video decoder for the track, if there is one. (Each decoder adds its codec to the
/// match.)
#[allow(clippy::match_single_binding)]
pub fn video_decoder(track: &Track, options: VideoOptions) -> Result<Box<dyn VideoDecoder>> {
    match &track.codec {
        Codec::Vp8 | Codec::Vp9 => vp9::decoder(track, options),
        Codec::Av1 => av1::decoder(track, options),
        Codec::Mjpeg => mjpeg::decoder(track, options),
        #[cfg(feature = "prores")]
        Codec::ProRes(_) => prores::decoder(track, options),
        _ => Err(Error::NoDecoder(track.codec.name())),
    }
}

/// A software audio decoder for the track, if there is one. AAC is not among them: it comes from
/// the platform (AudioToolbox, Media Foundation) first; see [`audio_decoder_last_resort`].
pub fn audio_decoder(track: &Track) -> Result<Box<dyn AudioDecoder>> {
    audio::decoder(track, false)
}

/// The software decoders that are only used when the platform's failed: AAC-LC.
pub fn audio_decoder_last_resort(track: &Track) -> Result<Box<dyn AudioDecoder>> {
    audio::decoder(track, true)
}
