//! WAV files: 16- and 24-bit integer or 32-bit float samples, the sizes patched in when the
//! file is finished, and RF64 (EBU Tech 3306) when the sound passes what a RIFF size can hold.
//!
//! The file starts with a `JUNK` chunk the size of RF64's `ds64`, so a file that outgrows RIFF
//! becomes RF64 by rewriting headers in place; nothing is copied.

use std::fs::File;
use std::io::{BufWriter, Seek, SeekFrom, Write};
use std::path::Path;

use crate::Error;

/// How the samples are stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WavFormat {
    Int16,
    Int24,
    Float32,
}

impl WavFormat {
    pub fn bytes(self) -> u32 {
        match self {
            WavFormat::Int16 => 2,
            WavFormat::Int24 => 3,
            WavFormat::Float32 => 4,
        }
    }
}

/// A WAV file being written from interleaved 32-bit float sound.
pub struct WavWriter {
    out: BufWriter<File>,
    format: WavFormat,
    channels: u32,
    data_bytes: u64,
    /// 16-bit output is dithered (triangular noise) so quiet passages don't turn to distortion.
    dither: bool,
    noise: u64,
}

/// Where the `data` chunk's header starts: RIFF header (12), `JUNK` (8 + 28), `fmt ` (8 + 16
/// or 40).
fn data_header_at(extensible: bool) -> u64 {
    12 + 36 + 8 + if extensible { 40 } else { 16 }
}

impl WavWriter {
    /// Creates `path`; `dither` applies to [`WavFormat::Int16`] only.
    pub fn create(
        path: impl AsRef<Path>,
        format: WavFormat,
        sample_rate: u32,
        channels: u32,
        dither: bool,
    ) -> Result<WavWriter, Error> {
        let path = path.as_ref();
        if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
            std::fs::create_dir_all(dir)?;
        }
        if !(1..=65_535).contains(&channels) || sample_rate == 0 {
            return Err(Error::Mux("a WAV file needs a sample rate and at least one channel".into()));
        }
        let extensible = channels > 2;
        let mut out = BufWriter::with_capacity(1 << 20, File::create(path)?);
        let bits = format.bytes() * 8;
        let block = format.bytes() * channels;
        let tag: u16 = if format == WavFormat::Float32 { 3 } else { 1 };
        out.write_all(b"RIFF")?;
        out.write_all(&0u32.to_le_bytes())?;
        out.write_all(b"WAVE")?;
        out.write_all(b"JUNK")?;
        out.write_all(&28u32.to_le_bytes())?;
        out.write_all(&[0u8; 28])?;
        out.write_all(b"fmt ")?;
        out.write_all(&(if extensible { 40u32 } else { 16 }).to_le_bytes())?;
        out.write_all(&(if extensible { 0xFFFEu16 } else { tag }).to_le_bytes())?;
        out.write_all(&(channels as u16).to_le_bytes())?;
        out.write_all(&sample_rate.to_le_bytes())?;
        out.write_all(&(sample_rate * block).to_le_bytes())?;
        out.write_all(&(block as u16).to_le_bytes())?;
        out.write_all(&(bits as u16).to_le_bytes())?;
        if extensible {
            out.write_all(&22u16.to_le_bytes())?;
            out.write_all(&(bits as u16).to_le_bytes())?;
            // the speakers in order, as many as there are channels (up to 18)
            let mask: u32 = if channels >= 32 { u32::MAX } else { (1u32 << channels.min(18)) - 1 };
            out.write_all(&mask.to_le_bytes())?;
            // KSDATAFORMAT_SUBTYPE_PCM or _IEEE_FLOAT: the format tag, then the fixed tail
            out.write_all(&tag.to_le_bytes())?;
            out.write_all(&[0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71])?;
        }
        out.write_all(b"data")?;
        out.write_all(&0u32.to_le_bytes())?;
        Ok(WavWriter {
            out,
            format,
            channels,
            data_bytes: 0,
            dither: dither && format == WavFormat::Int16,
            noise: 0x9E37_79B9_7F4A_7C15,
        })
    }

    fn rand(&mut self) -> f32 {
        self.noise ^= self.noise << 13;
        self.noise ^= self.noise >> 7;
        self.noise ^= self.noise << 17;
        (self.noise >> 40) as f32 / (1u64 << 24) as f32
    }

    /// Appends interleaved `samples` (−1.0 to 1.0; whole frames).
    pub fn write_f32(&mut self, samples: &[f32]) -> Result<(), Error> {
        if !samples.len().is_multiple_of(self.channels as usize) {
            return Err(Error::Mux("WAV samples must be whole frames".into()));
        }
        let mut buf = Vec::with_capacity(samples.len() * self.format.bytes() as usize);
        for &x in samples {
            match self.format {
                WavFormat::Float32 => buf.extend_from_slice(&x.to_le_bytes()),
                WavFormat::Int16 => {
                    let d = if self.dither { self.rand() - self.rand() } else { 0.0 };
                    let v = (x * 32768.0 + d).round().clamp(-32768.0, 32767.0) as i16;
                    buf.extend_from_slice(&v.to_le_bytes());
                }
                WavFormat::Int24 => {
                    let v = (x * 8_388_608.0).round().clamp(-8_388_608.0, 8_388_607.0) as i32;
                    buf.extend_from_slice(&v.to_le_bytes()[..3]);
                }
            }
        }
        self.data_bytes += buf.len() as u64;
        self.out.write_all(&buf)?;
        Ok(())
    }

    /// Frames written so far.
    pub fn frames(&self) -> u64 {
        self.data_bytes / (self.format.bytes() * self.channels) as u64
    }

    /// Patches the sizes in (turning the file into RF64 when it needs to be); returns its length.
    pub fn finish(mut self) -> Result<u64, Error> {
        let extensible = self.channels > 2;
        if self.data_bytes % 2 == 1 {
            self.out.write_all(&[0])?;
        }
        self.out.flush()?;
        let file = self.out.get_mut();
        let len = file.seek(SeekFrom::End(0))?;
        let data_at = data_header_at(extensible);
        let riff_size = len - 8;
        if riff_size >= u32::MAX as u64 - 1 {
            // RF64: the real sizes in `ds64`, 0xFFFFFFFF in their places
            file.seek(SeekFrom::Start(0))?;
            file.write_all(b"RF64")?;
            file.write_all(&u32::MAX.to_le_bytes())?;
            file.seek(SeekFrom::Start(12))?;
            file.write_all(b"ds64")?;
            file.write_all(&28u32.to_le_bytes())?;
            file.write_all(&riff_size.to_le_bytes())?;
            file.write_all(&self.data_bytes.to_le_bytes())?;
            file.write_all(&(self.data_bytes / (self.format.bytes() * self.channels) as u64).to_le_bytes())?;
            file.write_all(&0u32.to_le_bytes())?;
            file.seek(SeekFrom::Start(data_at + 4))?;
            file.write_all(&u32::MAX.to_le_bytes())?;
        } else {
            file.seek(SeekFrom::Start(4))?;
            file.write_all(&(riff_size as u32).to_le_bytes())?;
            file.seek(SeekFrom::Start(data_at + 4))?;
            file.write_all(&(self.data_bytes as u32).to_le_bytes())?;
        }
        file.sync_all()?;
        Ok(len)
    }
}
