//! MP4, MOV, M4A, 3GP: progressive and fragmented, from ISO/IEC 14496-12 and the QuickTime File
//! Format. (Being written.)

use crate::demux::{Demuxer, Source};
use crate::sniff::Format;
use crate::{Error, Result};

/// An MP4 or QuickTime file's demuxer.
pub struct Mp4Demuxer {
    _private: (),
}

impl Mp4Demuxer {
    pub fn open(_src: Box<dyn Source>, format: Format) -> Result<Mp4Demuxer> {
        Err(Error::Unsupported(format))
    }
}

impl Demuxer for Mp4Demuxer {
    fn format(&self) -> Format {
        Format::Mp4
    }
    fn tracks(&self) -> &[crate::packet::Track] {
        &[]
    }
    fn duration_ns(&self) -> Option<i64> {
        None
    }
    fn select(&mut self, _tracks: &[usize]) {}
    fn read(&mut self) -> Result<Option<crate::packet::Packet>> {
        Ok(None)
    }
    fn seek(&mut self, _track: usize, ts: i64, _mode: crate::demux::SeekMode) -> Result<i64> {
        Ok(ts)
    }
}
