//! lightair-media's behaviour through its public surface: the files it reads, the times it gives
//! them, what it says about each track, and the sound its software decoders make. Inputs are
//! built in the tests (see `support`), never read from a corpus; the few files that must come
//! from FFmpeg's encoders are tiny, made here, and kept in `fixtures` with how each was made.

mod support;

#[cfg(target_os = "macos")]
mod apple_video;
mod audio_files;
mod clips;
mod damage;
mod decoders;
mod dxva;
mod headers;
mod heif;
mod mkv;
mod mp4;
#[cfg(feature = "net")]
mod net;
mod ogg;
mod probe;
mod reader;
mod recordings;
mod sniff;
mod soft_video;
mod stills;
mod time;
mod ts;
#[cfg(target_os = "macos")]
mod vt;
#[cfg(windows)]
mod windows_sound;
