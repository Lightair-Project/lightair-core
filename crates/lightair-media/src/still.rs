//! Still pictures: PNG, JPEG, GIF, WebP, BMP and TIFF through the `image` and `gif` crates,
//! HEIC and AVIF through the platform's image decoder (ImageIO on Apple platforms; on Windows
//! HEIC through Lightair's own HEIF reader and the GPU's HEVC decoding, AVIF through the same
//! reader and rav1d).
//!
//! Pictures come out as 8-bit RGBA with **premultiplied alpha**, the same as
//! [`PixelFormat::Rgba8`], in a [`CpuImage`], with the file's orientation (JPEG/TIFF/WebP EXIF)
//! already applied: what the picture looks like is what the pixels are. Colour profiles are not
//! applied: pixels are taken as sRGB (ImageIO converts to sRGB for HEIC and AVIF). Pictures of
//! more than 8 bits per channel are reduced to 8.
//!
//! - [`read_still`]: the (first) picture of a file.
//! - [`still_size`], [`probe_still`]: size and kind from the header, without decoding.
//! - [`still_frames`]: every frame of an animated GIF or WebP with its delay.

use std::fs::File;
use std::io::{BufReader, Read};
use std::path::Path;

use bytes::Bytes;
use image::metadata::Orientation;
use image::{AnimationDecoder, DynamicImage, ImageDecoder, ImageFormat, RgbaImage};

use crate::decode::{CpuImage, PixelFormat, Plane};
use crate::sniff::{self, Format};
use crate::{Error, Result};

/// A decoded still: RGBA8, premultiplied, upright.
#[derive(Debug, Clone, PartialEq)]
pub struct StillImage {
    pub width: u32,
    pub height: u32,
    pub image: CpuImage,
}

impl StillImage {
    /// The pixels, tightly packed rows of `width * 4` bytes (R, G, B, A premultiplied).
    pub fn rgba(&self) -> &[u8] {
        &self.image.planes[0].data
    }

    fn from_premultiplied(width: u32, height: u32, data: Vec<u8>) -> StillImage {
        StillImage {
            width,
            height,
            image: CpuImage {
                width,
                height,
                format: PixelFormat::Rgba8,
                planes: vec![Plane { data: Bytes::from(data), stride: width as usize * 4 }],
            },
        }
    }

    fn from_straight(img: RgbaImage) -> StillImage {
        let (w, h) = img.dimensions();
        let mut data = img.into_raw();
        premultiply(&mut data);
        StillImage::from_premultiplied(w, h, data)
    }
}

/// One frame of an animation: the whole picture as it looks, and how long it stays.
#[derive(Debug, Clone, PartialEq)]
pub struct StillFrame {
    pub image: StillImage,
    pub delay_ms: u32,
}

/// What a still file is, from its header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StillInfo {
    pub format: Format,
    /// The size as shown (orientation applied).
    pub width: u32,
    pub height: u32,
    /// More than one frame (animated GIF or WebP).
    pub animated: bool,
}

/// What a still file is, or `None` when it isn't a picture Lightair reads. Reads headers only.
pub fn probe_still(path: &Path) -> Option<StillInfo> {
    let format = sniff::sniff_file(path).ok().filter(|f| f.is_image())?;
    let (width, height, animated) = header(path, format).ok()?;
    Some(StillInfo { format, width, height, animated })
}

/// A picture's size as shown (orientation applied), read from the header.
pub fn still_size(path: &Path) -> Result<(u32, u32)> {
    let format = image_format(path)?;
    header(path, format).map(|(w, h, _)| (w, h))
}

/// Decodes a picture; an animation's first frame.
pub fn read_still(path: &Path) -> Result<StillImage> {
    let format = image_format(path)?;
    match format {
        Format::Heic | Format::Avif => platform_decode(path, format),
        Format::Gif => match still_frames(path)?.next() {
            Some(frame) => Ok(frame?.image),
            None => Err(Error::Invalid("a GIF without frames".into())),
        },
        _ => {
            let (decoder, orientation) = open_decoder(path, format)?;
            let mut img = DynamicImage::from_decoder(decoder).map_err(invalid)?;
            img.apply_orientation(orientation);
            Ok(StillImage::from_straight(img.into_rgba8()))
        }
    }
}

/// Every frame of an animated GIF or WebP, in order (one frame for a picture that isn't).
pub fn still_frames(path: &Path) -> Result<StillFrames> {
    let format = image_format(path)?;
    match format {
        Format::Gif => Ok(StillFrames(Box::new(GifFrames::open(path)?))),
        Format::WebP => {
            let file = BufReader::new(File::open(path)?);
            let decoder = image::codecs::webp::WebPDecoder::new(file).map_err(invalid)?;
            if decoder.has_animation() {
                let frames = decoder.into_frames().map(|f| {
                    let f = f.map_err(invalid)?;
                    let (n, d) = f.delay().numer_denom_ms();
                    let delay_ms = n.checked_div(d).unwrap_or(0);
                    Ok(StillFrame { image: StillImage::from_straight(f.into_buffer()), delay_ms })
                });
                Ok(StillFrames(Box::new(frames)))
            } else {
                one_frame(path)
            }
        }
        _ => one_frame(path),
    }
}

fn one_frame(path: &Path) -> Result<StillFrames> {
    let frame = StillFrame { image: read_still(path)?, delay_ms: 0 };
    Ok(StillFrames(Box::new(std::iter::once(Ok(frame)))))
}

/// The frames of [`still_frames`].
pub struct StillFrames(Box<dyn Iterator<Item = Result<StillFrame>>>);

impl Iterator for StillFrames {
    type Item = Result<StillFrame>;

    fn next(&mut self) -> Option<Self::Item> {
        self.0.next()
    }
}

fn invalid(e: image::ImageError) -> Error {
    match e {
        image::ImageError::IoError(e) => Error::Io(e),
        image::ImageError::Unsupported(_) => Error::Invalid(format!("a picture feature Lightair doesn't read: {e}")),
        e => Error::Invalid(e.to_string()),
    }
}

/// The format of an image file by its content; anything else is an error naming what it is.
fn image_format(path: &Path) -> Result<Format> {
    let f = sniff::sniff_file(path)?;
    if f.is_image() { Ok(f) } else { Err(Error::Unsupported(f)) }
}

fn image_crate_format(f: Format) -> Option<ImageFormat> {
    Some(match f {
        Format::Png => ImageFormat::Png,
        Format::Jpeg => ImageFormat::Jpeg,
        Format::Gif => ImageFormat::Gif,
        Format::WebP => ImageFormat::WebP,
        Format::Bmp => ImageFormat::Bmp,
        Format::Tiff => ImageFormat::Tiff,
        _ => return None,
    })
}

fn open_decoder(path: &Path, format: Format) -> Result<(impl ImageDecoder + use<>, Orientation)> {
    let fmt = image_crate_format(format).ok_or(Error::Unsupported(format))?;
    let reader = image::ImageReader::with_format(BufReader::new(File::open(path)?), fmt);
    let mut decoder = reader.into_decoder().map_err(invalid)?;
    let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    Ok((decoder, orientation))
}

fn swaps(o: Orientation) -> bool {
    matches!(
        o,
        Orientation::Rotate90 | Orientation::Rotate270 | Orientation::Rotate90FlipH | Orientation::Rotate270FlipH
    )
}

/// Size as shown and whether it's animated, from the header.
fn header(path: &Path, format: Format) -> Result<(u32, u32, bool)> {
    match format {
        Format::Heic | Format::Avif => platform_size(path, format).map(|(w, h)| (w, h, false)),
        Format::Gif => {
            let mut opts = gif::DecodeOptions::new();
            opts.set_color_output(gif::ColorOutput::Indexed);
            let mut d = opts.read_info(BufReader::new(File::open(path)?)).map_err(gif_err)?;
            let (w, h) = (u32::from(d.width()), u32::from(d.height()));
            let mut n = 0;
            while n < 2 && d.next_frame_info().map_err(gif_err)?.is_some() {
                n += 1;
            }
            Ok((w, h, n > 1))
        }
        Format::WebP => {
            let decoder = image::codecs::webp::WebPDecoder::new(BufReader::new(File::open(path)?)).map_err(invalid)?;
            let (w, h) = decoder.dimensions();
            Ok((w, h, decoder.has_animation()))
        }
        _ => {
            let (decoder, o) = open_decoder(path, format)?;
            let (w, h) = decoder.dimensions();
            Ok(if swaps(o) { (h, w, false) } else { (w, h, false) })
        }
    }
}

fn gif_err(e: gif::DecodingError) -> Error {
    match e {
        gif::DecodingError::Io(e) => Error::Io(e),
        e => Error::Invalid(e.to_string()),
    }
}

/// Straight RGBA to premultiplied, in place (rounded).
fn premultiply(data: &mut [u8]) {
    for px in data.as_chunks_mut::<4>().0 {
        let a = u32::from(px[3]);
        if a != 255 {
            for c in &mut px[..3] {
                *c = ((u32::from(*c) * a + 127) / 255) as u8;
            }
        }
    }
}

/// A GIF's frames drawn onto the canvas the way viewers show them: each frame over the last,
/// with its disposal method (leave, clear to transparent, restore the previous picture) applied
/// before the next. A delay of 10 ms or less is shown as 100 ms, as browsers do.
struct GifFrames<R: Read + Send> {
    decoder: gif::Decoder<R>,
    width: usize,
    height: usize,
    canvas: Vec<u8>,
    saved: Option<Vec<u8>>,
    /// The last frame's rectangle and disposal, applied before drawing the next.
    dispose: Option<(gif::DisposalMethod, usize, usize, usize, usize)>,
    done: bool,
}

impl GifFrames<BufReader<File>> {
    fn open(path: &Path) -> Result<Self> {
        let mut opts = gif::DecodeOptions::new();
        opts.set_color_output(gif::ColorOutput::RGBA);
        let decoder = opts.read_info(BufReader::new(File::open(path)?)).map_err(gif_err)?;
        let (width, height) = (usize::from(decoder.width()), usize::from(decoder.height()));
        Ok(GifFrames {
            decoder,
            width,
            height,
            canvas: vec![0; width * height * 4],
            saved: None,
            dispose: None,
            done: false,
        })
    }
}

impl<R: Read + Send> GifFrames<R> {
    fn next_frame(&mut self) -> Result<Option<StillFrame>> {
        if let Some((method, left, top, w, h)) = self.dispose.take() {
            match method {
                gif::DisposalMethod::Background => {
                    for y in top..(top + h).min(self.height) {
                        let row = (y * self.width + left) * 4;
                        let end = (y * self.width + (left + w).min(self.width)) * 4;
                        self.canvas[row..end].fill(0);
                    }
                }
                gif::DisposalMethod::Previous => {
                    if let Some(prev) = self.saved.take() {
                        self.canvas = prev;
                    }
                }
                _ => {}
            }
        }
        let Some(frame) = self.decoder.read_next_frame().map_err(gif_err)? else { return Ok(None) };
        let (left, top) = (usize::from(frame.left), usize::from(frame.top));
        let (w, h) = (usize::from(frame.width), usize::from(frame.height));
        if frame.dispose == gif::DisposalMethod::Previous {
            self.saved = Some(self.canvas.clone());
        }
        for y in 0..h.min(self.height.saturating_sub(top)) {
            for x in 0..w.min(self.width.saturating_sub(left)) {
                let src = &frame.buffer[(y * w + x) * 4..(y * w + x) * 4 + 4];
                if src[3] != 0 {
                    let dst = ((top + y) * self.width + left + x) * 4;
                    self.canvas[dst..dst + 4].copy_from_slice(src);
                }
            }
        }
        let delay_ms = match u32::from(frame.delay) {
            0 | 1 => 100,
            d => d * 10,
        };
        self.dispose = Some((frame.dispose, left, top, w, h));
        let mut data = self.canvas.clone();
        premultiply(&mut data);
        Ok(Some(StillFrame {
            image: StillImage::from_premultiplied(self.width as u32, self.height as u32, data),
            delay_ms,
        }))
    }
}

impl<R: Read + Send> Iterator for GifFrames<R> {
    type Item = Result<StillFrame>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        match self.next_frame() {
            Ok(Some(f)) => Some(Ok(f)),
            Ok(None) => {
                self.done = true;
                None
            }
            Err(e) => {
                self.done = true;
                Some(Err(e))
            }
        }
    }
}

// Platform decoders: HEIC and AVIF.

#[cfg(any(target_os = "macos", target_os = "ios"))]
fn platform_decode(path: &Path, _format: Format) -> Result<StillImage> {
    apple::decode(path)
}

#[cfg(any(target_os = "macos", target_os = "ios"))]
fn platform_size(path: &Path, _format: Format) -> Result<(u32, u32)> {
    apple::size(path)
}

// Windows: HEIC through Lightair's own reading of the HEIF boxes and the GPU's HEVC decoding
// (`decode::windows::heif`); no Microsoft extension is needed on a GPU that decodes HEVC. AVIF
// through the same boxes (alpha plane, grids, rotation and mirroring included) and its AV1 items
// decoded by rav1d (`decode::dxva::heif::decode_avif`); without the `av1` feature it's "can't
// read" and the caller falls back.
#[cfg(windows)]
fn platform_decode(path: &Path, format: Format) -> Result<StillImage> {
    let file = std::fs::read(path)?;
    let image = match format {
        // opaque RGBA8, so straight and premultiplied alike
        Format::Heic => crate::decode::windows::heif::decode_heic(&file)?,
        // premultiplied, as the alpha plane asks
        #[cfg(feature = "av1")]
        Format::Avif => crate::decode::dxva::heif::decode_avif(&file)?,
        _ => return Err(Error::Unsupported(format)),
    };
    Ok(StillImage { width: image.width, height: image.height, image })
}

#[cfg(windows)]
fn platform_size(path: &Path, format: Format) -> Result<(u32, u32)> {
    match format {
        Format::Heic => crate::decode::windows::heif::heic_size(&std::fs::read(path)?),
        #[cfg(feature = "av1")]
        Format::Avif => crate::decode::dxva::heif::avif_size(&std::fs::read(path)?),
        _ => Err(Error::Unsupported(format)),
    }
}

#[cfg(not(any(target_os = "macos", target_os = "ios", windows)))]
fn platform_decode(_path: &Path, format: Format) -> Result<StillImage> {
    Err(Error::Unsupported(format))
}

#[cfg(not(any(target_os = "macos", target_os = "ios", windows)))]
fn platform_size(_path: &Path, format: Format) -> Result<(u32, u32)> {
    Err(Error::Unsupported(format))
}

#[cfg(any(target_os = "macos", target_os = "ios"))]
mod apple {
    //! HEIC and AVIF through ImageIO: the image drawn into an sRGB, premultiplied RGBA bitmap,
    //! then turned upright by its orientation property.

    use core::ffi::c_void;

    use objc2_core_foundation::{CFNumber, CFRetained, CFString, CFURL, CFURLPathStyle, CGPoint, CGRect, CGSize};
    use objc2_core_graphics::{
        CGBitmapContextCreate, CGColorSpace, CGContext, CGImage, CGImageAlphaInfo, CGImageByteOrderInfo,
        kCGColorSpaceSRGB,
    };
    use objc2_image_io::{CGImageSource, kCGImagePropertyOrientation};

    use super::*;

    fn open(path: &Path) -> Result<(CFRetained<CGImageSource>, usize)> {
        let text = path.to_str().ok_or_else(|| Error::Invalid("a path that isn't text".into()))?;
        let url = CFURL::with_file_system_path(
            None,
            Some(&CFString::from_str(text)),
            CFURLPathStyle::CFURLPOSIXPathStyle,
            false,
        )
        .ok_or_else(|| Error::Invalid("not a usable path".into()))?;
        // SAFETY: plain calls on objects this function owns.
        unsafe {
            let src = CGImageSource::with_url(&url, None)
                .ok_or_else(|| Error::Invalid("the picture can't be read on this computer".into()))?;
            if src.count() == 0 {
                return Err(Error::Invalid("a picture file without a picture".into()));
            }
            let index = src.primary_image_index();
            Ok((src, index))
        }
    }

    fn orientation(src: &CGImageSource, index: usize) -> Orientation {
        // SAFETY: the dictionary's orientation entry, when there is one, is a CFNumber.
        unsafe {
            let Some(props) = src.properties_at_index(index, None) else { return Orientation::NoTransforms };
            let key: *const CFString = kCGImagePropertyOrientation;
            let v = props.value(key.cast::<c_void>());
            if v.is_null() {
                return Orientation::NoTransforms;
            }
            let n = &*v.cast::<CFNumber>();
            n.as_i32()
                .and_then(|o| u8::try_from(o).ok())
                .and_then(Orientation::from_exif)
                .unwrap_or(Orientation::NoTransforms)
        }
    }

    pub fn size(path: &Path) -> Result<(u32, u32)> {
        let (src, index) = open(path)?;
        // SAFETY: plain calls.
        let img = unsafe { src.image_at_index(index, None) }
            .ok_or_else(|| Error::Invalid("the picture can't be decoded on this computer".into()))?;
        let (w, h) = (CGImage::width(Some(&img)) as u32, CGImage::height(Some(&img)) as u32);
        Ok(if swaps(orientation(&src, index)) { (h, w) } else { (w, h) })
    }

    pub fn decode(path: &Path) -> Result<StillImage> {
        let (src, index) = open(path)?;
        let o = orientation(&src, index);
        // SAFETY: plain calls.
        let img = unsafe { src.image_at_index(index, None) }
            .ok_or_else(|| Error::Invalid("the picture can't be decoded on this computer".into()))?;
        let (w, h) = (CGImage::width(Some(&img)), CGImage::height(Some(&img)));
        if w == 0 || h == 0 {
            return Err(Error::Invalid("an empty picture".into()));
        }
        let mut data = vec![0u8; w * h * 4];
        // SAFETY: the context draws into `data`, which outlives it (it is dropped first) and holds
        // `h` rows of `w * 4` bytes.
        unsafe {
            let space = CGColorSpace::with_name(Some(kCGColorSpaceSRGB))
                .ok_or_else(|| Error::Invalid("no sRGB colour space".into()))?;
            let ctx: CFRetained<CGContext> = CGBitmapContextCreate(
                data.as_mut_ptr().cast::<c_void>(),
                w,
                h,
                8,
                w * 4,
                Some(&space),
                CGImageAlphaInfo::PremultipliedLast.0 | CGImageByteOrderInfo::Order32Big.0,
            )
            .ok_or_else(|| Error::Invalid("couldn't make a bitmap to draw the picture in".into()))?;
            let rect =
                CGRect { origin: CGPoint { x: 0.0, y: 0.0 }, size: CGSize { width: w as f64, height: h as f64 } };
            CGContext::draw_image(Some(&ctx), rect, Some(&img));
        }
        let (mut w, mut h) = (w as u32, h as u32);
        if o != Orientation::NoTransforms {
            // The turn doesn't care what the pixels mean, premultiplied or not.
            let mut dynimg = DynamicImage::ImageRgba8(
                RgbaImage::from_raw(w, h, data).ok_or_else(|| Error::Invalid("bad bitmap size".into()))?,
            );
            dynimg.apply_orientation(o);
            let out = dynimg.into_rgba8();
            (w, h) = out.dimensions();
            data = out.into_raw();
        }
        Ok(StillImage::from_premultiplied(w, h, data))
    }
}
