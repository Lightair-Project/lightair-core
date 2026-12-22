//! lightair-encode's files and encoders through their public surface: what Lightair writes
//! (MP4, MOV, M4A, Matroska, WebM, GIF, PNG, WAV, FLAC) and what its software encoders make
//! (FFV1), read back and decoded by Lightair's own reader (lightair-media). FFV1 alone has no
//! Lightair decoder: its pictures are checked back bit for bit by FFmpeg's in the comparison job
//! (the `ffmpeg-oracle` feature). And who goes first when a media engine can't take everything.

mod support;

mod matroska;
mod mp4;
mod share;
mod software;
mod stills;
