//! lightair-encode's files and encoders through their public surface: what Lightair writes
//! (MP4, MOV, M4A, Matroska, WebM, GIF, PNG, WAV, FLAC) and what its software encoders make
//! (VP9 with and without alpha, AV1, FFV1), read back and decoded by Lightair's own reader
//! (lightair-media), never by FFmpeg. FFV1 alone has no Lightair decoder: its bit-exactness is
//! checked with FFmpeg when FFmpeg is installed, and skipped when it isn't.

mod support;

mod matroska;
mod mp4;
mod software;
mod stills;
