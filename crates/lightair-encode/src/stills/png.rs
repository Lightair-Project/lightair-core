//! PNG pictures: 8 or 16 bits a channel, with or without alpha, singly or as a numbered
//! sequence (`frame_00001.png`, ...).

use std::fs::File;
use std::io::BufWriter;
use std::path::{Path, PathBuf};

use crate::Error;

/// How hard the encoder works on the file's size.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Effort {
    /// Quick: for a sequence of many frames.
    Fast,
    Default,
    /// Smallest files.
    Best,
}

fn encode_error(e: png::EncodingError) -> Error {
    match e {
        png::EncodingError::IoError(io) => Error::Io(io),
        other => Error::Mux(format!("PNG: {other}")),
    }
}

fn write(
    path: &Path,
    width: u32,
    height: u32,
    depth: png::BitDepth,
    alpha: bool,
    effort: Effort,
    data: &[u8],
) -> Result<(), Error> {
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir)?;
    }
    let mut encoder = png::Encoder::new(BufWriter::new(File::create(path)?), width, height);
    encoder.set_color(if alpha { png::ColorType::Rgba } else { png::ColorType::Rgb });
    encoder.set_depth(depth);
    encoder.set_compression(match effort {
        Effort::Fast => png::Compression::Fast,
        Effort::Default => png::Compression::Default,
        Effort::Best => png::Compression::Best,
    });
    let mut writer = encoder.write_header().map_err(encode_error)?;
    writer.write_image_data(data).map_err(encode_error)?;
    writer.finish().map_err(encode_error)
}

/// The picture's channels as PNG stores them: RGBA or RGB.
fn channels8(rgba: &[u8], alpha: bool) -> Vec<u8> {
    if alpha { rgba.to_vec() } else { rgba.as_chunks::<4>().0.iter().flat_map(|p| [p[0], p[1], p[2]]).collect() }
}

fn channels16(rgba: &[u16], alpha: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(rgba.len() * 2);
    for p in rgba.as_chunks::<4>().0 {
        for &v in &p[..if alpha { 4 } else { 3 }] {
            out.extend_from_slice(&v.to_be_bytes());
        }
    }
    out
}

fn check(len: usize, width: u32, height: u32) -> Result<(), Error> {
    if len != width as usize * height as usize * 4 {
        return Err(Error::Mux("a PNG picture needs width × height RGBA pixels".into()));
    }
    Ok(())
}

/// Writes an 8-bit picture from RGBA pixels (straight alpha); `alpha` false leaves it out.
pub fn write_rgba8(
    path: impl AsRef<Path>,
    width: u32,
    height: u32,
    rgba: &[u8],
    alpha: bool,
    effort: Effort,
) -> Result<(), Error> {
    check(rgba.len(), width, height)?;
    write(path.as_ref(), width, height, png::BitDepth::Eight, alpha, effort, &channels8(rgba, alpha))
}

/// Writes a 16-bit picture from RGBA pixels (straight alpha); `alpha` false leaves it out.
pub fn write_rgba16(
    path: impl AsRef<Path>,
    width: u32,
    height: u32,
    rgba: &[u16],
    alpha: bool,
    effort: Effort,
) -> Result<(), Error> {
    check(rgba.len(), width, height)?;
    write(path.as_ref(), width, height, png::BitDepth::Sixteen, alpha, effort, &channels16(rgba, alpha))
}

/// A numbered sequence of pictures in a folder: `<prefix><number>.png`, the number padded to
/// `digits`.
pub struct PngSequence {
    dir: PathBuf,
    prefix: String,
    digits: usize,
    next: u32,
    alpha: bool,
    effort: Effort,
}

impl PngSequence {
    /// Pictures from number `first` on.
    pub fn new(dir: impl Into<PathBuf>, prefix: impl Into<String>, first: u32, digits: usize, alpha: bool) -> Self {
        PngSequence {
            dir: dir.into(),
            prefix: prefix.into(),
            digits: digits.clamp(1, 9),
            next: first,
            alpha,
            effort: Effort::Fast,
        }
    }

    pub fn effort(mut self, effort: Effort) -> Self {
        self.effort = effort;
        self
    }

    /// The path picture number `n` has.
    pub fn path_of(&self, n: u32) -> PathBuf {
        self.dir.join(format!("{}{:0width$}.png", self.prefix, n, width = self.digits))
    }

    /// The next picture, 8-bit RGBA; returns its path.
    pub fn push_rgba8(&mut self, width: u32, height: u32, rgba: &[u8]) -> Result<PathBuf, Error> {
        let path = self.path_of(self.next);
        write_rgba8(&path, width, height, rgba, self.alpha, self.effort)?;
        self.next += 1;
        Ok(path)
    }

    /// The next picture, 16-bit RGBA; returns its path.
    pub fn push_rgba16(&mut self, width: u32, height: u32, rgba: &[u16]) -> Result<PathBuf, Error> {
        let path = self.path_of(self.next);
        write_rgba16(&path, width, height, rgba, self.alpha, self.effort)?;
        self.next += 1;
        Ok(path)
    }

    /// Pictures written so far.
    pub fn count(&self, first: u32) -> u32 {
        self.next - first
    }
}
