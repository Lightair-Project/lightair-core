//! What a file is, by its first bytes, never its extension. (Being written: only the
//! container signatures every demuxer needs to be reached are here so far.)

use crate::Result;
use crate::demux::Source;

/// A file format, as recognised by its content.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Format {
    Mp4,
    Mov,
    Matroska,
    WebM,
    Ogg,
    MpegTs,
    Wav,
    Aiff,
    Caf,
    Mp3,
    Flac,
    Adts,
    Png,
    Jpeg,
    Gif,
    WebP,
    Bmp,
    Tiff,
    Heic,
    Avif,
    /// Formats Lightair recognises and doesn't read (decision D6): named in the message.
    Avi,
    Asf,
    Flv,
    MpegPs,
    Unknown,
}

impl Format {
    /// The name people know it by ("MP4", "QuickTime movie", "AVI"…).
    pub fn name(self) -> &'static str {
        match self {
            Format::Mp4 => "MP4",
            Format::Mov => "QuickTime movie",
            Format::Matroska => "Matroska",
            Format::WebM => "WebM",
            Format::Ogg => "Ogg",
            Format::MpegTs => "MPEG transport stream",
            Format::Wav => "WAV",
            Format::Aiff => "AIFF",
            Format::Caf => "Core Audio file",
            Format::Mp3 => "MP3",
            Format::Flac => "FLAC",
            Format::Adts => "AAC",
            Format::Png => "PNG",
            Format::Jpeg => "JPEG",
            Format::Gif => "GIF",
            Format::WebP => "WebP",
            Format::Bmp => "BMP",
            Format::Tiff => "TIFF",
            Format::Heic => "HEIC",
            Format::Avif => "AVIF",
            Format::Avi => "AVI",
            Format::Asf => "Windows Media",
            Format::Flv => "Flash video",
            Format::MpegPs => "MPEG program stream",
            Format::Unknown => "unknown",
        }
    }

    /// A still picture (or an animated one read as stills).
    pub fn is_image(self) -> bool {
        matches!(
            self,
            Format::Png
                | Format::Jpeg
                | Format::Gif
                | Format::WebP
                | Format::Bmp
                | Format::Tiff
                | Format::Heic
                | Format::Avif
        )
    }
}

/// How many bytes [`sniff`] looks at.
pub const SNIFF_LEN: usize = 4096;

/// The format of data starting with `head` (up to [`SNIFF_LEN`] bytes).
pub fn sniff(head: &[u8]) -> Format {
    let at = |o: usize, s: &[u8]| head.len() >= o + s.len() && &head[o..o + s.len()] == s;
    if at(4, b"ftyp") {
        if at(8, b"qt  ") {
            return Format::Mov;
        }
        return Format::Mp4;
    }
    if at(0, &[0x1A, 0x45, 0xDF, 0xA3]) {
        return Format::Matroska;
    }
    if at(0, b"OggS") {
        return Format::Ogg;
    }
    if at(0, b"RIFF") && at(8, b"WAVE") {
        return Format::Wav;
    }
    if at(0, b"fLaC") {
        return Format::Flac;
    }
    Format::Unknown
}

/// Reads the start of `src` and sniffs it (the position is left wherever reading stopped).
pub fn sniff_source(src: &mut dyn Source) -> Result<Format> {
    let mut head = vec![0u8; SNIFF_LEN];
    let mut n = 0;
    while n < head.len() {
        let r = src.read(&mut head[n..])?;
        if r == 0 {
            break;
        }
        n += r;
    }
    Ok(sniff(&head[..n]))
}
