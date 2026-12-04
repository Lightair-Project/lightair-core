//! lightair-media's behaviour through its public surface: the files it reads, the times it gives
//! them, what it says about each track, and the sound its software decoders make. Inputs are
//! built in the tests (see `support`), never read from a corpus, and nothing here needs FFmpeg.

mod support;

mod audio_files;
mod damage;
mod decoders;
mod headers;
mod mkv;
mod mp4;
mod ogg;
mod probe;
mod reader;
mod recordings;
mod sniff;
mod stills;
mod time;
mod ts;
