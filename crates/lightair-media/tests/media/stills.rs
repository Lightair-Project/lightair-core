//! Still pictures: premultiplied alpha, EXIF orientation, GIF frames, sizes from the header.

use std::path::{Path, PathBuf};

use image::{ExtendedColorType, ImageEncoder, Rgba, RgbaImage};
use lightair_media::probe::probe;
use lightair_media::still::{read_still, still_frames, still_size};
use lightair_media::{Error, Format};

fn save_png(dir: &Path, name: &str, img: &RgbaImage) -> PathBuf {
    let p = dir.join(name);
    img.save(&p).unwrap();
    p
}

fn px(img: &lightair_media::still::StillImage, x: u32, y: u32) -> [u8; 4] {
    let i = ((y * img.width + x) * 4) as usize;
    img.rgba()[i..i + 4].try_into().unwrap()
}

#[test]
fn pictures_come_out_with_premultiplied_alpha() {
    let dir = tempfile::tempdir().unwrap();
    let mut img = RgbaImage::new(4, 1);
    img.put_pixel(0, 0, Rgba([200, 100, 50, 255]));
    img.put_pixel(1, 0, Rgba([200, 100, 50, 128]));
    img.put_pixel(2, 0, Rgba([200, 100, 50, 0]));
    img.put_pixel(3, 0, Rgba([255, 255, 255, 51]));
    let s = read_still(&save_png(dir.path(), "a.png", &img)).unwrap();
    assert_eq!((s.width, s.height), (4, 1));
    assert_eq!(px(&s, 0, 0), [200, 100, 50, 255], "opaque stays as it is");
    assert_eq!(px(&s, 1, 0), [100, 50, 25, 128], "colour is multiplied by alpha");
    assert_eq!(px(&s, 2, 0), [0, 0, 0, 0], "fully transparent is black");
    assert_eq!(px(&s, 3, 0), [51, 51, 51, 51]);
    assert_eq!(s.image.planes[0].stride, 16);
}

/// 32 x 16: the left half red, the right half blue, as a JPEG with the given EXIF orientation.
fn oriented_jpeg(dir: &Path, orientation: u16) -> PathBuf {
    let img = RgbaImage::from_fn(32, 16, |x, _| if x < 16 { Rgba([255, 0, 0, 255]) } else { Rgba([0, 0, 255, 255]) });
    let rgb = image::DynamicImage::ImageRgba8(img).into_rgb8();
    let mut jpeg = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 95)
        .write_image(rgb.as_raw(), 32, 16, ExtendedColorType::Rgb8)
        .unwrap();
    // APP1 "Exif" with one IFD entry: Orientation (0x0112), SHORT
    let mut tiff = b"MM\0*\0\0\0\x08".to_vec();
    tiff.extend_from_slice(&[0, 1, 0x01, 0x12, 0, 3, 0, 0, 0, 1]);
    tiff.extend_from_slice(&orientation.to_be_bytes());
    tiff.extend_from_slice(&[0, 0, 0, 0, 0, 0]);
    let mut app1 = vec![0xFF, 0xE1];
    app1.extend_from_slice(&((2 + 6 + tiff.len()) as u16).to_be_bytes());
    app1.extend_from_slice(b"Exif\0\0");
    app1.extend(tiff);
    let mut out = jpeg[..2].to_vec();
    out.extend(app1);
    out.extend_from_slice(&jpeg[2..]);
    let p = dir.join(format!("o{orientation}.jpg"));
    std::fs::write(&p, out).unwrap();
    p
}

fn dominant(p: [u8; 4]) -> &'static str {
    match (p[0] > 150, p[2] > 150) {
        (true, false) => "red",
        (false, true) => "blue",
        _ => "other",
    }
}

#[test]
fn a_jpegs_exif_orientation_is_applied_to_the_pixels_and_to_the_size_read_from_the_header() {
    let dir = tempfile::tempdir().unwrap();
    // orientation, size as shown, the colour at the left (or top) and at the right (or bottom)
    let cases = [
        (1u16, (32, 16), "red", "blue"),
        (2, (32, 16), "blue", "red"),
        (3, (32, 16), "blue", "red"),
        (6, (16, 32), "red", "blue"),
        (8, (16, 32), "blue", "red"),
    ];
    for (o, (w, h), first, second) in cases {
        let path = oriented_jpeg(dir.path(), o);
        assert_eq!(still_size(&path).unwrap(), (w, h), "orientation {o}: size from the header");
        let s = read_still(&path).unwrap();
        assert_eq!((s.width, s.height), (w, h), "orientation {o}");
        let (a, b) = if w > h { (px(&s, 4, 8), px(&s, 28, 8)) } else { (px(&s, 8, 4), px(&s, 8, 28)) };
        assert_eq!((dominant(a), dominant(b)), (first, second), "orientation {o}: {a:?} {b:?}");
    }
}

#[test]
fn a_gif_gives_each_frame_whole_with_its_delay_and_disposal_applied() {
    use gif::{DisposalMethod, Encoder, Frame, Repeat};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.gif");
    let mut enc = Encoder::new(std::fs::File::create(&path).unwrap(), 8, 8, &[]).unwrap();
    enc.set_repeat(Repeat::Infinite).unwrap();
    let solid = |w: u16, h: u16, rgba: [u8; 4]| -> Vec<u8> { rgba.repeat(w as usize * h as usize) };
    // red everywhere (kept); a blue square 100 ms, cleared afterwards; a green corner with delay 0
    let mut f1 = Frame::from_rgba(8, 8, &mut solid(8, 8, [255, 0, 0, 255]));
    f1.delay = 5;
    f1.dispose = DisposalMethod::Keep;
    let mut f2 = Frame::from_rgba(4, 4, &mut solid(4, 4, [0, 0, 255, 255]));
    (f2.left, f2.top, f2.delay, f2.dispose) = (2, 2, 20, DisposalMethod::Background);
    let mut f3 = Frame::from_rgba(2, 2, &mut solid(2, 2, [0, 255, 0, 255]));
    (f3.left, f3.top, f3.delay, f3.dispose) = (0, 0, 0, DisposalMethod::Keep);
    for f in [&f1, &f2, &f3] {
        enc.write_frame(f).unwrap();
    }
    drop(enc);

    let frames: Vec<_> = still_frames(&path).unwrap().map(|f| f.unwrap()).collect();
    assert_eq!(frames.len(), 3);
    assert_eq!(
        frames.iter().map(|f| f.delay_ms).collect::<Vec<_>>(),
        [50, 200, 100],
        "a delay of 0 is shown as 100 ms"
    );
    assert_eq!(px(&frames[1].image, 3, 3), [0, 0, 255, 255], "the blue square over the red");
    assert_eq!(px(&frames[1].image, 0, 7), [255, 0, 0, 255], "the red frame stays under it");
    assert_eq!(px(&frames[2].image, 3, 3), [0, 0, 0, 0], "the square was cleared before the next frame");
    assert_eq!(px(&frames[2].image, 0, 0), [0, 255, 0, 255]);
    assert_eq!(px(&frames[2].image, 7, 7), [255, 0, 0, 255]);
}

#[test]
fn a_pictures_size_is_read_from_its_header_without_the_pixels() {
    let dir = tempfile::tempdir().unwrap();
    let path = save_png(dir.path(), "big.png", &RgbaImage::from_pixel(64, 48, Rgba([1, 2, 3, 255])));
    // everything up to the first bytes of the pixel data
    let bytes = std::fs::read(&path).unwrap();
    let idat = bytes.windows(4).position(|w| w == b"IDAT").unwrap();
    let head = dir.path().join("head.png");
    std::fs::write(&head, &bytes[..idat + 6]).unwrap();
    assert_eq!(still_size(&head).unwrap(), (64, 48));
    let info = probe(&head).unwrap();
    assert_eq!((info.format, info.still, info.duration_ns, info.tracks.len()), (Format::Png, Some((64, 48)), 0, 0));
    assert!(read_still(&head).is_err(), "decoding does need the pixels");
}

#[test]
fn something_that_is_not_a_picture_is_said_to_be_what_it_is() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("notes.png");
    std::fs::write(&p, b"hello, I am not a picture at all").unwrap();
    assert!(matches!(read_still(&p), Err(Error::Unsupported(Format::Unknown))));
    assert!(matches!(still_size(&p), Err(Error::Unsupported(Format::Unknown))));
}
