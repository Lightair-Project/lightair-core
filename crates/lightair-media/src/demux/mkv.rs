//! Matroska and WebM, from RFC 9559 and the WebM spec. (Being written.)

use crate::demux::{Demuxer, Source};
use crate::sniff::Format;
use crate::{Error, Result};

pub fn open(src: Box<dyn Source>, format: Format) -> Result<Box<dyn Demuxer>> {
    let _ = src;
    Err(Error::Unsupported(format))
}
