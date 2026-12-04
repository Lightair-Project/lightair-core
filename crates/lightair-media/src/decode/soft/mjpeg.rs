//! Motion JPEG in software through zune-jpeg: every packet is one JPEG picture, so every packet
//! is a sync sample and nothing is held back.
//!
//! Pictures come out as 8-bit [`PixelFormat::Rgba8`] (opaque, so premultiplied and straight
//! agree), converted from YCbCr by zune-jpeg's SIMD colour conversion with the JFIF matrix
//! (BT.601, full range). The result is within rounding of other decoders' but not bit-identical:
//! JPEG leaves the inverse DCT and chroma upsampling to the decoder.

use std::collections::VecDeque;

use bytes::Bytes;
use zune_core::bytestream::ZCursor;
use zune_core::colorspace::ColorSpace;
use zune_core::options::DecoderOptions;
use zune_jpeg::JpegDecoder;

use crate::decode::{CpuImage, Image, PixelFormat, Pixels, Plane, VideoDecoder, VideoFrame, VideoOptions};
use crate::packet::{Codec, Colour, Packet, Track};
use crate::{Error, Result};

/// The decoder for a Motion JPEG track.
pub fn decoder(track: &Track, _options: VideoOptions) -> Result<Box<dyn VideoDecoder>> {
    if track.codec != Codec::Mjpeg {
        return Err(Error::NoDecoder(track.codec.name()));
    }
    Ok(Box::new(Mjpeg { out: VecDeque::new() }))
}

struct Mjpeg {
    out: VecDeque<VideoFrame>,
}

/// RGB as decoded: BT.709 primaries and transfer for the colours of a camera or capture card's
/// JPEG, with no matrix left to apply.
const RGB_COLOUR: Colour = Colour { primaries: 1, transfer: 1, matrix: 0, full_range: true };

impl VideoDecoder for Mjpeg {
    fn name(&self) -> &str {
        "zune-jpeg"
    }

    fn send(&mut self, packet: &Packet) -> Result<()> {
        let options = DecoderOptions::default().jpeg_set_out_colorspace(ColorSpace::RGBA);
        let mut decoder = JpegDecoder::new_with_options(ZCursor::new(&packet.data[..]), options);
        let pixels = decoder.decode().map_err(|e| Error::Invalid(format!("JPEG picture: {e:?}")))?;
        let info = decoder.info().ok_or_else(|| Error::Invalid("a JPEG picture without a header".into()))?;
        let (w, h) = (info.width as u32, info.height as u32);
        if pixels.len() != w as usize * h as usize * 4 {
            return Err(Error::Invalid("a JPEG picture of an unexpected size".into()));
        }
        self.out.push_back(VideoFrame {
            pts: packet.pts,
            duration: packet.duration,
            image: Image {
                pixels: Pixels::Cpu(CpuImage {
                    width: w,
                    height: h,
                    format: PixelFormat::Rgba8,
                    planes: vec![Plane { data: Bytes::from(pixels), stride: w as usize * 4 }],
                }),
                colour: RGB_COLOUR,
                width: w,
                height: h,
            },
        });
        Ok(())
    }

    fn receive(&mut self) -> Result<Option<VideoFrame>> {
        Ok(self.out.pop_front())
    }

    fn flush(&mut self) -> Result<()> {
        Ok(())
    }

    fn reset(&mut self) -> Result<()> {
        self.out.clear();
        Ok(())
    }
}
