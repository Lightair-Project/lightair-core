//! FLAC: [`FlacEncoder`] turns sound into FLAC frames (what MP4 and Matroska carry as packets),
//! and [`FlacWriter`] writes a `.flac` file from them. The encoding is `flacenc`'s (Apache-2.0).

use std::fs::File;
use std::io::{BufWriter, Seek, SeekFrom, Write};
use std::path::Path;

use flacenc::bitsink::ByteSink;
use flacenc::component::{BitRepr, StreamInfo};
use flacenc::config;
use flacenc::encode_fixed_size_frame;
use flacenc::error::Verified;
use flacenc::error::Verify;
use flacenc::source::{Context, Fill, FrameBuf};

use crate::Error;
use crate::format::AudioFormat;

/// One FLAC frame: `frames` samples per channel starting at `start_frame`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlacFrame {
    pub data: Vec<u8>,
    pub frames: u32,
    /// The first sample's number in the stream.
    pub start_frame: u64,
}

/// Interleaved sound in, FLAC frames out (16 or 24 bits; a fixed block size).
pub struct FlacEncoder {
    config: Verified<config::Encoder>,
    info: StreamInfo,
    md5: Context,
    block: usize,
    channels: usize,
    bits: u32,
    sample_rate: u32,
    buf: Option<FrameBuf>,
    /// Interleaved samples waiting for a whole block.
    pending: Vec<i32>,
    frame_number: usize,
    start_frame: u64,
}

fn err(what: &str, e: impl std::fmt::Display) -> Error {
    Error::Mux(format!("FLAC {what}: {e}"))
}

impl FlacEncoder {
    /// `bits` is 16 or 24; `block_size` 32 to 65535 samples (4096 is usual).
    pub fn new(sample_rate: u32, channels: u32, bits: u32, block_size: u32) -> Result<FlacEncoder, Error> {
        if !matches!(bits, 16 | 24) {
            return Err(Error::Unsupported("FLAC is written at 16 or 24 bits".into()));
        }
        if !(1..=8).contains(&channels) {
            return Err(Error::Unsupported("FLAC takes 1 to 8 channels".into()));
        }
        let block = block_size.clamp(32, 65_535) as usize;
        let mut config = config::Encoder::default();
        config.block_size = block;
        config.multithread = false;
        let config = config.into_verified().map_err(|e| err("settings", e.1))?;
        let mut info =
            StreamInfo::new(sample_rate as usize, channels as usize, bits as usize).map_err(|e| err("format", e))?;
        info.set_block_sizes(block, block).map_err(|e| err("block size", e))?;
        Ok(FlacEncoder {
            config,
            info,
            md5: Context::new(bits as usize, channels as usize),
            block,
            channels: channels as usize,
            bits,
            sample_rate,
            buf: Some(FrameBuf::with_size(channels as usize, block).map_err(|e| err("buffer", e))?),
            pending: Vec::new(),
            frame_number: 0,
            start_frame: 0,
        })
    }

    /// Encodes `interleaved` samples (−1.0 to 1.0, whole frames); returns the frames they
    /// completed.
    pub fn push_f32(&mut self, interleaved: &[f32]) -> Result<Vec<FlacFrame>, Error> {
        let scale = (1u32 << (self.bits - 1)) as f32;
        let max = scale - 1.0;
        let ints: Vec<i32> = interleaved.iter().map(|&x| (x * scale).round().clamp(-scale, max) as i32).collect();
        self.push_i32(&ints)
    }

    /// Encodes `interleaved` integer samples already at the encoder's bit depth.
    pub fn push_i32(&mut self, interleaved: &[i32]) -> Result<Vec<FlacFrame>, Error> {
        self.pending.extend_from_slice(interleaved);
        let per = self.block * self.channels;
        let mut out = Vec::new();
        let mut used = 0;
        while self.pending.len() - used >= per {
            let block: Vec<i32> = self.pending[used..used + per].to_vec();
            used += per;
            out.push(self.encode_block(&block, self.block)?);
        }
        self.pending.drain(..used);
        Ok(out)
    }

    /// The last, shorter frame, if any sound is left.
    pub fn finish(&mut self) -> Result<Vec<FlacFrame>, Error> {
        let left = std::mem::take(&mut self.pending);
        if left.is_empty() {
            return Ok(Vec::new());
        }
        let n = left.len() / self.channels;
        let mut tail = FrameBuf::with_size(self.channels, n).map_err(|e| err("buffer", e))?;
        tail.fill_interleaved(&left).map_err(|e| err("input", e))?;
        let frame = self.encode(&tail, &left, n)?;
        Ok(vec![frame])
    }

    fn encode_block(&mut self, block: &[i32], n: usize) -> Result<FlacFrame, Error> {
        // the buffer is taken out for the call, as `encode` borrows the encoder again
        let mut buf = self.buf.take().expect("the buffer is put back after every block");
        let result =
            buf.fill_interleaved(block).map_err(|e| err("input", e)).and_then(|()| self.encode(&buf, block, n));
        self.buf = Some(buf);
        result
    }

    fn encode(&mut self, buf: &FrameBuf, interleaved: &[i32], n: usize) -> Result<FlacFrame, Error> {
        let frame = encode_fixed_size_frame(&self.config, buf, self.frame_number, &self.info)
            .map_err(|e| err("encoding", e))?;
        let mut sink = ByteSink::new();
        frame.write(&mut sink).map_err(|e| err("output", e))?;
        self.info.update_frame_info(&frame);
        self.md5.fill_interleaved(interleaved).map_err(|e| err("checksum", e))?;
        self.frame_number += 1;
        let start = self.start_frame;
        self.start_frame += n as u64;
        Ok(FlacFrame { data: sink.into_inner(), frames: n as u32, start_frame: start })
    }

    /// The 34-byte STREAMINFO for what has been encoded so far (complete after
    /// [`FlacEncoder::finish`]), with the sound's checksum.
    pub fn stream_info(&self) -> Vec<u8> {
        let mut info = self.info.clone();
        // a fixed block size: the short last block is not counted in the minimum
        info.set_block_sizes(self.block, self.block).expect("the block size was accepted at the start");
        if self.frame_number == 0 {
            // nothing encoded yet: the frame sizes and the checksum are unknown (zero)
            info.set_frame_sizes(0, 0).expect("zero frame sizes are valid");
        } else {
            info.set_md5_digest(&self.md5.md5_digest());
        }
        let mut sink = ByteSink::new();
        info.write(&mut sink).expect("a stream info writes");
        sink.into_inner()
    }

    /// The stream's format for a container track (call it at the start: the STREAMINFO there
    /// has the block size and no totals, which readers accept).
    pub fn format(&self) -> AudioFormat {
        AudioFormat::flac(self.sample_rate, self.channels as u32, self.bits, self.block as u32, &self.stream_info())
    }
}

/// A `.flac` file being written from interleaved 32-bit float sound.
pub struct FlacWriter {
    out: BufWriter<File>,
    encoder: FlacEncoder,
    frames: u64,
}

impl FlacWriter {
    pub fn create(
        path: impl AsRef<Path>,
        sample_rate: u32,
        channels: u32,
        bits: u32,
        block_size: u32,
    ) -> Result<FlacWriter, Error> {
        let path = path.as_ref();
        if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
            std::fs::create_dir_all(dir)?;
        }
        let encoder = FlacEncoder::new(sample_rate, channels, bits, block_size)?;
        let mut out = BufWriter::with_capacity(1 << 20, File::create(path)?);
        out.write_all(b"fLaC")?;
        // STREAMINFO, the last metadata block; rewritten with the totals when finished
        out.write_all(&[0x80, 0, 0, 34])?;
        out.write_all(&encoder.stream_info())?;
        Ok(FlacWriter { out, encoder, frames: 0 })
    }

    /// Appends interleaved `samples` (−1.0 to 1.0, whole frames).
    pub fn write_f32(&mut self, samples: &[f32]) -> Result<(), Error> {
        for f in self.encoder.push_f32(samples)? {
            self.frames += f.frames as u64;
            self.out.write_all(&f.data)?;
        }
        Ok(())
    }

    /// Writes the last frame and the totals; returns the file's length.
    pub fn finish(mut self) -> Result<u64, Error> {
        for f in self.encoder.finish()? {
            self.frames += f.frames as u64;
            self.out.write_all(&f.data)?;
        }
        self.out.flush()?;
        let file = self.out.get_mut();
        let len = file.seek(SeekFrom::End(0))?;
        file.seek(SeekFrom::Start(8))?;
        file.write_all(&self.encoder.stream_info())?;
        file.sync_all()?;
        Ok(len)
    }
}
