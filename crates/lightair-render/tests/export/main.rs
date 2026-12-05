//! Exports, proxies and reversed clips made by Lightair's own encoders and writers (the
//! `export` feature), read back and decoded by Lightair's own reader: each container's codec,
//! size, frames in order, colour tags, sound length and loudness, real 10-bit pictures, kept
//! alpha; proxies fitted and upright with a keyframe every half second; reversed pictures and
//! sound; and the export panel's presets and saved settings. Media are made here (VP9 clips,
//! WAVs, PNGs) and read through `NativeBackend`: nothing needs FFmpeg. Tests that draw skip
//! without a GPU; VideoToolbox's codecs (H.264, HEVC, ProRes, AAC) are tested on macOS only.

mod clips;
mod formats;
mod presets;
mod support;
