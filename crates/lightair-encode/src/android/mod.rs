//! Android's encoders through the NDK's `AMediaCodec` (Android 10 and later):
//!
//! - [`VideoEncoder`]: H.264 or HEVC from an input surface (`ANativeWindow`) the renderer draws
//!   into (lightair-render's `android::EncoderSurface`), each picture's time the buffer's
//!   timestamp; encoded pictures go to the sink from the encoder's own thread, as length-prefixed
//!   NAL units with the stream's format, for lightair-encode's writers.
//! - [`AudioEncoder`]: AAC-LC from interleaved float.

mod audio;
mod video;

pub use audio::AudioEncoder;
pub use video::VideoEncoder;

use crate::format::Color;

/// MediaFormat's colour keys for `color`: (`color-standard`, `color-range`, `color-transfer`).
pub(crate) fn colour_keys(color: Color) -> (i32, i32, i32) {
    let standard = match color.matrix {
        5 => 2,      // BT.601 PAL
        6 => 4,      // BT.601 NTSC
        9 | 10 => 6, // BT.2020
        _ => 1,      // BT.709
    };
    let range = if color.full_range { 1 } else { 2 };
    let transfer = match color.transfer {
        16 => 6, // ST 2084
        18 => 7, // HLG
        8 => 1,  // linear
        _ => 3,  // SDR video
    };
    (standard, range, transfer)
}
