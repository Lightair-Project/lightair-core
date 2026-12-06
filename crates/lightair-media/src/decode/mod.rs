//! Decoders: packets in, pictures and samples out, in presentation order.
//!
//! Video and audio decoders take [`Packet`]s with their timestamps and give back frames with the
//! same timestamps (in the track's timebase). Platform decoders come first (VideoToolbox and
//! AudioToolbox on Apple platforms, Media Foundation's decoder MFTs on Windows); software
//! decoders cover what a platform lacks; on Android (the `android` feature) the phone's
//! MediaCodec decoders through the NDK. [`video_decoder`] and [`audio_decoder`] pick, trying
//! each in order and falling back on failure.

use bytes::Bytes;

use crate::packet::{Codec, Colour, Packet, Track};
use crate::{Error, Result};

#[cfg(all(feature = "android", target_os = "android"))]
pub mod android;
#[cfg(any(target_os = "macos", target_os = "ios"))]
pub mod apple;
pub mod dxva;
pub mod soft;
#[cfg(windows)]
pub mod windows;

/// How a picture's samples are laid out in memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PixelFormat {
    /// 8-bit RGBA, premultiplied alpha.
    Rgba8,
    /// 8-bit BGRA, premultiplied alpha.
    Bgra8,
    /// 16-bit float RGBA, premultiplied alpha, linear or not as `Image::colour` says.
    Rgba16F,
    /// 8-bit Y plane, then interleaved CbCr at half size (4:2:0).
    Nv12,
    /// 10-bit in the high bits of 16-bit samples, Y then interleaved CbCr (4:2:0).
    P010,
    /// 10-bit 4:2:2, Y then interleaved CbCr, 16-bit samples (VideoToolbox's `x422`/`P210`).
    P210,
    /// Planar Y, Cb, Cr at `depth` bits (8: one byte per sample; more: two, little-endian, in
    /// the low bits), chroma shifted by `chroma_shift` (log2 of the horizontal and vertical
    /// factors).
    Yuv { depth: u8, chroma_shift: (u8, u8) },
    /// Planar Y, Cb, Cr, A at `depth` bits, 4:4:4 (ProRes 4444 with alpha in software).
    Yuva444 { depth: u8 },
    /// Planar Y, Cb, Cr, A at `depth` bits (as [`PixelFormat::Yuv`]), chroma shifted by
    /// `chroma_shift`, alpha at full size and full range, straight (VP9 with alpha).
    YuvaPlanar { depth: u8, chroma_shift: (u8, u8) },
}

/// One plane of a CPU picture.
#[derive(Debug, Clone, PartialEq)]
pub struct Plane {
    pub data: Bytes,
    /// Bytes per row.
    pub stride: usize,
}

/// A decoded picture in memory.
#[derive(Debug, Clone, PartialEq)]
pub struct CpuImage {
    pub width: u32,
    pub height: u32,
    pub format: PixelFormat,
    pub planes: Vec<Plane>,
}

/// A decoded picture: where it lives and how to read its colours.
#[derive(Debug, Clone)]
pub struct Image {
    pub pixels: Pixels,
    /// As the stream says, else the container: what neither says stays unspecified (2), as every
    /// decoder reports it, for the one default where it's drawn ([`Colour::or_default_for`]).
    pub colour: Colour,
    /// Picture size (the decoder's output; rotation is the track's, applied when drawn).
    pub width: u32,
    pub height: u32,
}

/// Where a picture's pixels are.
#[derive(Debug, Clone)]
pub enum Pixels {
    Cpu(CpuImage),
    /// The decoder's own IOSurface-backed `CVPixelBuffer` (NV12, P010, P210, BGRA or 4444 with
    /// alpha), handed on with no copy.
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    PixelBuffer(apple::PixelBufferRef),
    /// A texture on the engine's Direct3D 11 device (NV12, P010 or BGRA), shareable with the
    /// compositor.
    #[cfg(windows)]
    D3d11(windows::TextureRef),
    /// Android: the decoder's own `AHardwareBuffer` (from its image reader), for the GPU to
    /// sample with no copy.
    #[cfg(all(feature = "android", target_os = "android"))]
    HardwareBuffer(android::HardwareBufferRef),
}

/// A decoded video frame.
#[derive(Debug, Clone)]
pub struct VideoFrame {
    /// Presentation time in the track's timebase.
    pub pts: i64,
    pub duration: i64,
    pub image: Image,
}

/// Decoded audio: interleaved f32 samples in [-1, 1].
#[derive(Debug, Clone, PartialEq)]
pub struct AudioFrame {
    /// Presentation time of the first sample, in samples at `rate` (priming already dropped:
    /// never negative once handed out by the reader).
    pub pts: i64,
    pub rate: u32,
    pub channels: u16,
    pub samples: Vec<f32>,
}

impl AudioFrame {
    pub fn frames(&self) -> usize {
        self.samples.len() / self.channels.max(1) as usize
    }
}

/// A video decoder: packets in decode order in, frames in presentation order out.
pub trait VideoDecoder: Send {
    /// Its name, for logs and the bench ("VideoToolbox H.264", "rav1d").
    fn name(&self) -> &str;
    /// Takes one packet. May hold it until more arrive (reordering).
    fn send(&mut self, packet: &Packet) -> Result<()>;
    /// The next frame ready, in presentation order.
    fn receive(&mut self) -> Result<Option<VideoFrame>>;
    /// The end of the stream (or of a seek's run): every held frame becomes ready.
    fn flush(&mut self) -> Result<()>;
    /// Forgets everything held, for a seek (the next packet is a sync sample).
    fn reset(&mut self) -> Result<()>;
}

/// An audio decoder.
pub trait AudioDecoder: Send {
    fn name(&self) -> &str;
    fn send(&mut self, packet: &Packet) -> Result<()>;
    /// The next decoded run of samples. `pts` is in samples at the output rate, counted from the
    /// packet's `pts` (so it may be negative for priming: the reader trims it).
    fn receive(&mut self) -> Result<Option<AudioFrame>>;
    fn flush(&mut self) -> Result<()>;
    fn reset(&mut self) -> Result<()>;
}

/// What a video decoder should produce.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoOptions {
    /// Pictures on the GPU when the platform allows it (IOSurface, D3D11); `false` for CPU
    /// pictures (stills, thumbnails, the bench's comparisons).
    pub gpu: bool,
    /// Decoder precision kept (P010 for 10-bit); `false` asks for 8-bit output.
    pub keep_depth: bool,
}

impl Default for VideoOptions {
    fn default() -> VideoOptions {
        VideoOptions { gpu: true, keep_depth: true }
    }
}

/// The best video decoder for a track on this platform.
pub fn video_decoder(track: &Track, options: VideoOptions) -> Result<Box<dyn VideoDecoder>> {
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    match apple::video_decoder(track, options) {
        Ok(d) => return Ok(d),
        Err(e) => tracing::debug!("VideoToolbox can't decode track {}: {e}", track.index),
    }
    // the platform's reason, kept when software has no decoder either: it says more (a missing
    // extension, a format the GPU doesn't take)
    #[cfg(windows)]
    let platform = match windows::video_decoder(track, options) {
        Ok(d) => return Ok(d),
        Err(e) => {
            tracing::debug!("Media Foundation can't decode track {}: {e}", track.index);
            Some(e)
        }
    };
    #[cfg(not(windows))]
    let platform: Option<Error> = None;
    #[cfg(all(feature = "android", target_os = "android"))]
    match android::video_decoder(track, options) {
        Ok(d) => return Ok(d),
        Err(e) => tracing::debug!("MediaCodec can't decode track {}: {e}", track.index),
    }
    soft::video_decoder(track, options).map_err(|e| match (e, platform) {
        (Error::NoDecoder(_), Some(p @ Error::NoDecoder(_))) => p,
        (Error::NoDecoder(_), _) => Error::NoDecoder(track.codec.name()),
        (e, _) => e,
    })
}

/// The best audio decoder for a track on this platform, giving samples at the track's own rate
/// and channel count.
///
/// Software first, except AAC: the platform's decoder takes it (patents, HE-AAC), and the
/// software AAC-LC decoder is the last resort if the platform failed.
pub fn audio_decoder(track: &Track) -> Result<Box<dyn AudioDecoder>> {
    if track.codec != Codec::Aac {
        match soft::audio_decoder(track) {
            Ok(d) => return Ok(d),
            Err(e) => tracing::debug!("no software decoder for track {}: {e}", track.index),
        }
    }
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    match apple::audio_decoder(track) {
        Ok(d) => return Ok(d),
        Err(e) => tracing::debug!("AudioToolbox can't decode track {}: {e}", track.index),
    }
    #[cfg(windows)]
    match windows::audio_decoder(track) {
        Ok(d) => return Ok(d),
        Err(e) => tracing::debug!("Media Foundation can't decode track {}: {e}", track.index),
    }
    #[cfg(all(feature = "android", target_os = "android"))]
    match android::audio_decoder(track) {
        Ok(d) => return Ok(d),
        Err(e) => tracing::debug!("MediaCodec can't decode track {}: {e}", track.index),
    }
    if track.codec == Codec::Aac {
        match soft::audio_decoder_last_resort(track) {
            Ok(d) => return Ok(d),
            Err(e) => tracing::debug!("no software AAC decoder for track {}: {e}", track.index),
        }
    }
    Err(Error::NoDecoder(track.codec.name()))
}
