//! HEIC stills on Windows: the HEIF boxes read by Lightair ([`crate::decode::dxva::heif`]), the
//! HEVC tiles decoded by the GPU through Lightair's own Direct3D 11 decoding (Media
//! Foundation's HEVC decoder if that can't), then put together. Neither WIC's HEIF extension
//! nor Microsoft's HEVC extension is needed on a GPU that decodes HEVC.

use bytes::Bytes;

use crate::decode::dxva::heif::{self, HeifImage};
use crate::decode::{CpuImage, Pixels, VideoOptions};
use crate::packet::{Codec, Colour, Packet, Rotation, Track, TrackKind, VideoInfo};
use crate::time::{Rational, Timebase};
use crate::{Error, Result};

/// The size a HEIC file's primary image is shown at (rotation applied), from its boxes alone.
pub fn heic_size(file: &[u8]) -> Result<(u32, u32)> {
    Ok(heif::parse(file)?.shown_size())
}

/// A HEIC file's primary image as RGBA8 (opaque, tightly packed rows), upright.
pub fn decode_heic(file: &[u8]) -> Result<CpuImage> {
    let image = heif::parse(file)?;
    let tiles = decode_tiles(&image)?;
    let colour = crate::headers::video_params(&Codec::Hevc, &image.hvcc)
        .and_then(|p| p.colour.map(|c| Colour { full_range: p.full_range.unwrap_or(c.full_range), ..c }))
        .unwrap_or(Colour { full_range: false, ..Colour::BT601 });
    heif::assemble(&image, &tiles, colour)
}

/// Decodes the image's tiles, each an HEVC picture with the shared `hvcC`.
pub fn decode_tiles(image: &HeifImage) -> Result<Vec<CpuImage>> {
    let params = crate::headers::video_params(&Codec::Hevc, &image.hvcc);
    let track = Track {
        index: 0,
        id: 1,
        kind: TrackKind::Video,
        codec: Codec::Hevc,
        config: Bytes::from(image.hvcc.clone()),
        alpha_config: None,
        timebase: Timebase::new(1, 1),
        duration: Some(image.tiles.len() as i64),
        samples: Some(image.tiles.len() as u64),
        video: Some(VideoInfo {
            width: image.tile_size.0,
            height: image.tile_size.1,
            rotation: Rotation::None,
            flip: false,
            pixel_aspect: Rational::new(1, 1),
            colour: Colour::UNSPECIFIED,
            frame_rate: None,
            bit_depth: params.as_ref().map_or(8, |p| p.bit_depth),
            chroma_shift: params.as_ref().map_or((1, 1), |p| p.chroma_shift),
            alpha: false,
        }),
        audio: None,
        language: None,
        title: None,
        default: true,
    };
    let options = VideoOptions { gpu: false, keep_depth: false };
    let mut decoder = super::video_decoder(&track, options)?;
    let mut out: Vec<Option<CpuImage>> = vec![None; image.tiles.len()];
    let take = |decoder: &mut Box<dyn crate::decode::VideoDecoder>, out: &mut Vec<Option<CpuImage>>| -> Result<()> {
        while let Some(f) = decoder.receive()? {
            if let (Pixels::Cpu(c), Some(slot)) = (f.image.pixels, out.get_mut(f.pts as usize)) {
                *slot = Some(c);
            }
        }
        Ok(())
    };
    for (i, data) in image.tiles.iter().enumerate() {
        let packet = Packet {
            track: 0,
            pts: i as i64,
            dts: i as i64,
            duration: 1,
            keyframe: true,
            data: data.clone(),
            alpha: None,
        };
        decoder.send(&packet)?;
        take(&mut decoder, &mut out)?;
    }
    decoder.flush()?;
    take(&mut decoder, &mut out)?;
    out.into_iter()
        .enumerate()
        .map(|(i, t)| t.ok_or_else(|| Error::Invalid(format!("HEIF: tile {i} didn't decode"))))
        .collect()
}
