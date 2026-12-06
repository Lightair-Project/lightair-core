//! Android's decoders through the NDK's `AMediaCodec` (Android 10 and later).
//!
//! - [`HardwareBufferRef`]: a decoded picture, the decoder's own `AHardwareBuffer` handed on with
//!   no copy (lightair-render imports it into Vulkan).
//! - Video: H.264, HEVC, VP8, VP9, AV1, MPEG-2 and MPEG-4 Part 2, where the phone has a decoder,
//!   into an `AImageReader`.
//! - Sound: AAC (LC, HE-AAC).
//! - [`ndk`]: owners of the NDK's codec, format and image reader objects (lightair-encode's
//!   encoders use them too).

mod audio;
mod buffer;
pub mod ndk;
mod video;

use std::sync::atomic::{AtomicBool, Ordering};

pub use audio::AndroidAudioDecoder;
pub use buffer::HardwareBufferRef;
pub use video::AndroidVideoDecoder;

use crate::Result;
use crate::decode::{AudioDecoder, VideoDecoder, VideoOptions};
use crate::packet::Track;

static GPU_BUFFERS: AtomicBool = AtomicBool::new(false);

/// Whether decoders hand out their pictures as GPU buffers ([`HardwareBufferRef`]): set by the
/// renderer once its device can import them; until then (and on a GPU that can't) pictures are
/// copied into memory.
pub fn set_gpu_buffers(on: bool) {
    GPU_BUFFERS.store(on, Ordering::Release);
}

pub fn gpu_buffers() -> bool {
    GPU_BUFFERS.load(Ordering::Acquire)
}

/// A MediaCodec decoder for the track, or [`crate::Error::NoDecoder`] when the phone has none for
/// its codec (the dispatch then tries a software decoder).
pub fn video_decoder(track: &Track, options: VideoOptions) -> Result<Box<dyn VideoDecoder>> {
    video::open(track, options)
}

/// A MediaCodec AAC decoder for the track, or [`crate::Error::NoDecoder`].
pub fn audio_decoder(track: &Track) -> Result<Box<dyn AudioDecoder>> {
    audio::open(track)
}
