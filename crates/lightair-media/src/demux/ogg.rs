//! Ogg (Opus, Vorbis, FLAC), from RFC 3533 and RFC 7845. (Being written.)

use crate::demux::{Demuxer, Source};
use crate::sniff::Format;
use crate::{Error, Result};

pub fn open(src: Box<dyn Source>) -> Result<Box<dyn Demuxer>> {
    let _ = src;
    Err(Error::Unsupported(Format::Ogg))
}
