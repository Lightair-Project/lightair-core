//! Files that aren't recordings of a live program: the writers an export uses for its stills
//! and sound files.
//!
//! - [`gif`]: animated GIF with Lightair's own palettes (Wu's quantiser refined by k-means),
//!   ordered or error-diffusion dithering, a global or a per-frame palette, frame differencing,
//!   delays and looping.
//! - [`png`]: PNG pictures and numbered PNG sequences, 8 or 16 bits, with or without alpha.
//! - [`wav`]: WAV with 16- or 24-bit integer or 32-bit float samples, RF64 past 4 GB.
//! - [`flac`]: FLAC files, and [`flac::FlacEncoder`] whose frames MP4 and Matroska carry.
//!
//! M4A files are made with [`crate::Recorder`] (`Container::M4a`) from AAC or Apple Lossless
//! packets.

pub mod flac;
pub mod gif;
pub mod png;
pub mod wav;
