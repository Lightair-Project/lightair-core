//! The files an export makes without a recorder: animated GIF (frames, delays, looping, the
//! palette's error, still areas that stay still, transparency), PNG at 8 and 16 bits, WAV at
//! 16, 24 and 32-bit float, and FLAC files, read back by Lightair's own reader (the `gif` and
//! `png` crates where it reads less: a GIF's loop count, a PNG's 16 bits).

use std::path::Path;

use lightair_encode::stills::flac::FlacWriter;
use lightair_encode::stills::gif::{Dither, GifOptions, GifWriter};
use lightair_encode::stills::png::{self, Effort, PngSequence};
use lightair_encode::stills::wav::{WavFormat, WavWriter};
use lightair_media::still::{StillFrame, read_still, still_frames};

use crate::support::{played, samples_long, signal};

const W: usize = 64;
const H: usize = 48;

/// Frame `i` of a few flat colours: a dark background, a red bar along the top, and a light
/// square that moves across.
fn flat_frame(i: usize) -> Vec<u8> {
    let mut px = vec![0u8; W * H * 4];
    for y in 0..H {
        for x in 0..W {
            let c: [u8; 4] = if y < 6 {
                [220, 30, 30, 255]
            } else if (8 * i..8 * i + 12).contains(&x) && (20..32).contains(&y) {
                [240, 240, 200, 255]
            } else {
                [20, 40, 60, 255]
            };
            px[(y * W + x) * 4..(y * W + x) * 4 + 4].copy_from_slice(&c);
        }
    }
    px
}

/// Frame `i` of a photo-like picture: smooth gradients in every channel (far more colours than a
/// palette holds) and a square that moves along the bottom rows only.
fn rich_frame(i: usize) -> Vec<u8> {
    let mut px = vec![0u8; W * H * 4];
    for y in 0..H {
        for x in 0..W {
            let mut c = [(x * 4) as u8, (y * 5) as u8, ((x + y) * 2) as u8, 255];
            if (6 * i..6 * i + 10).contains(&x) && y >= 36 {
                c = [255, 255 - (i * 20) as u8, 0, 255];
            }
            px[(y * W + x) * 4..(y * W + x) * 4 + 4].copy_from_slice(&c);
        }
    }
    px
}

fn frames_of(path: &Path) -> Vec<StillFrame> {
    still_frames(path).unwrap().map(|f| f.unwrap()).collect()
}

fn gif(path: &Path, opts: GifOptions, global: bool, frames: &[Vec<u8>], delay_ns: i64) {
    let training: Vec<&[u8]> = frames.iter().map(Vec::as_slice).collect();
    let mut w =
        if global { GifWriter::global(path, opts, &training) } else { GifWriter::per_frame(path, opts) }.unwrap();
    for f in frames {
        w.add_frame(f, delay_ns).unwrap();
    }
    assert_eq!(w.frames(), frames.len() as u64);
    w.finish().unwrap();
}

/// How many times a GIF plays after the first, by the `gif` crate's reading of it (`None`:
/// forever).
fn repeats(path: &Path) -> Option<u16> {
    let d = gif_decoder(path);
    match d.repeat() {
        ::gif::Repeat::Infinite => None,
        ::gif::Repeat::Finite(n) => Some(n),
    }
}

fn gif_decoder(path: &Path) -> ::gif::Decoder<std::fs::File> {
    ::gif::DecodeOptions::new().read_info(std::fs::File::open(path).unwrap()).unwrap()
}

#[test]
fn a_gif_of_few_colours_plays_every_frame_exactly_with_its_delays_and_loop() {
    let dir = tempfile::tempdir().unwrap();
    let pictures: Vec<Vec<u8>> = (0..6).map(flat_frame).collect();
    for (global, repeat) in [(true, None), (false, Some(2))] {
        let path = dir.path().join(format!("flat{global}.gif"));
        let opts = GifOptions { repeat, ..GifOptions::new(W as u16, H as u16) };
        // 15 frames a second: a frame is 6⅔ hundredths, so delays alternate without drifting
        gif(&path, opts, global, &pictures, 1_000_000_000 / 15);
        let frames = frames_of(&path);
        assert_eq!(frames.len(), 6, "global palette {global}");
        for (i, f) in frames.iter().enumerate() {
            assert!(f.image.rgba() == pictures[i].as_slice(), "global palette {global}: frame {i} as drawn");
        }
        let delays: Vec<u32> = frames.iter().map(|f| f.delay_ms).collect();
        assert_eq!(delays.iter().sum::<u32>(), 400, "six frames at 15 fps last 0.4 s: {delays:?}");
        assert!(delays.iter().all(|d| (60..=70).contains(d)), "{delays:?}");
        assert_eq!(repeats(&path), repeat, "global palette {global}");
    }
}

/// Peak signal to noise of `got` against `want` (RGB, 8-bit), in dB.
fn psnr_rgb(want: &[u8], got: &[u8]) -> f64 {
    let (mut se, mut n) = (0f64, 0f64);
    for (a, b) in want.as_chunks::<4>().0.iter().zip(got.as_chunks::<4>().0) {
        for k in 0..3 {
            se += (a[k] as f64 - b[k] as f64).powi(2);
            n += 1.0;
        }
    }
    10.0 * (255f64 * 255.0 / (se / n).max(1e-9)).log10()
}

#[test]
fn a_gif_of_a_photo_stays_close_to_it_and_what_doesnt_move_never_changes() {
    let dir = tempfile::tempdir().unwrap();
    let pictures: Vec<Vec<u8>> = (0..5).map(rich_frame).collect();
    for (global, dither) in [(true, Dither::Ordered), (false, Dither::Ordered), (true, Dither::Diffusion)] {
        let what = format!("global {global}, {dither:?}");
        let path = dir.path().join(format!("rich{global}{dither:?}.gif"));
        let opts = GifOptions { dither, ..GifOptions::new(W as u16, H as u16) };
        gif(&path, opts, global, &pictures, 100_000_000);
        let frames = frames_of(&path);
        assert_eq!(frames.len(), 5, "{what}");
        for (i, f) in frames.iter().enumerate() {
            // a 255-colour palette over these gradients measures well above 35 dB; a wrong
            // palette index or a misplaced rectangle falls far below 30
            let p = psnr_rgb(&pictures[i], f.image.rgba());
            assert!(p > 30.0, "{what}: frame {i} at {p:.1} dB");
        }
        // the top 36 rows never change in the input: shown the same in every frame, to the bit
        let top = W * 36 * 4;
        for (i, f) in frames.iter().enumerate().skip(1) {
            assert!(
                f.image.rgba()[..top] == frames[0].image.rgba()[..top],
                "{what}: the still part moved in frame {i}"
            );
        }
    }
}

#[test]
fn a_transparent_gif_keeps_its_see_through_pixels_and_clears_each_frame() {
    let dir = tempfile::tempdir().unwrap();
    // a red square on nothing, moving right
    let frame = |i: usize| -> Vec<u8> {
        let mut px = vec![0u8; W * H * 4];
        for y in 16..32 {
            for x in 10 * i..10 * i + 16 {
                px[(y * W + x) * 4..(y * W + x) * 4 + 4].copy_from_slice(&[230, 20, 20, 255]);
            }
        }
        px
    };
    let path = dir.path().join("cut.gif");
    let opts = GifOptions { transparency: true, ..GifOptions::new(W as u16, H as u16) };
    gif(&path, opts, false, &[frame(0), frame(1)], 100_000_000);
    let frames = frames_of(&path);
    let px =
        |f: &StillFrame, x: usize, y: usize| -> [u8; 4] { f.image.rgba()[(y * W + x) * 4..][..4].try_into().unwrap() };
    assert_eq!(px(&frames[0], 2, 2), [0, 0, 0, 0], "nothing is see-through");
    assert_eq!(px(&frames[0], 12, 20), [230, 20, 20, 255], "the square is solid");
    assert_eq!(px(&frames[1], 5, 20), [0, 0, 0, 0], "where the square was is cleared");
    assert_eq!(px(&frames[1], 22, 20), [230, 20, 20, 255], "it has moved");
}

#[test]
fn png_pictures_keep_every_sample_at_8_and_16_bits_and_sequences_are_numbered() {
    let dir = tempfile::tempdir().unwrap();
    // 16 bits with alpha: every sample exact, as the `png` crate reads it
    let deep: Vec<u16> = (0..W * H * 4).map(|i| ((i as u32).wrapping_mul(2_654_435_761) >> 16) as u16).collect();
    let path = dir.path().join("deep.png");
    png::write_rgba16(&path, W as u32, H as u32, &deep, true, Effort::Fast).unwrap();
    let mut reader =
        ::png::Decoder::new(std::io::BufReader::new(std::fs::File::open(&path).unwrap())).read_info().unwrap();
    let mut buf = vec![0u8; reader.output_buffer_size()];
    let info = reader.next_frame(&mut buf).unwrap();
    assert_eq!((info.bit_depth, info.color_type), (::png::BitDepth::Sixteen, ::png::ColorType::Rgba));
    let read: Vec<u16> = buf[..info.buffer_size()].as_chunks::<2>().0.iter().map(|b| u16::from_be_bytes(*b)).collect();
    assert!(read == deep, "16-bit samples come back exactly");

    // 8 bits, opaque, numbered as an export's frames are: Lightair reads each back as drawn
    let mut seq = PngSequence::new(dir.path().join("frames"), "frames_", 0, 5, false).effort(Effort::Fast);
    for i in 0..3 {
        let written = seq.push_rgba8(W as u32, H as u32, &flat_frame(i)).unwrap();
        assert_eq!(written, dir.path().join("frames").join(format!("frames_0000{i}.png")));
        let still = read_still(&written).unwrap();
        assert!(still.rgba() == flat_frame(i).as_slice(), "frame {i}");
    }
}

#[test]
fn wav_files_give_back_their_samples_at_16_and_24_bits_and_as_floats() {
    let dir = tempfile::tempdir().unwrap();
    let frames = 10_000 + 3;
    for channels in [2usize, 6] {
        for (format, bits) in [(WavFormat::Int16, 16), (WavFormat::Int24, 24), (WavFormat::Float32, 24)] {
            let what = format!("{format:?}, {channels} channels");
            let scale = (1i64 << (bits - 1)) as f32;
            // numbers each format holds exactly
            let input: Vec<f32> = signal(frames, channels, bits).iter().map(|&v| v as f32 / scale).collect();
            let path = dir.path().join(format!("{format:?}{channels}.wav"));
            let mut w = WavWriter::create(&path, format, 44_100, channels as u32, false).unwrap();
            for chunk in input.chunks(999 * channels) {
                w.write_f32(chunk).unwrap();
            }
            assert_eq!(w.frames(), frames as u64, "{what}");
            w.finish().unwrap();
            let (t, got) = played(&path);
            assert_eq!(t.audio.as_ref().map(|a| (a.rate, a.channels as usize)), Some((44_100, channels)), "{what}");
            assert_eq!(samples_long(&t, 44_100), frames as i64, "{what}: its length");
            assert!(got == input, "{what}: the same numbers back ({} of {})", got.len(), input.len());
        }
    }
}

#[test]
fn a_flac_file_gives_back_exactly_its_24_bit_samples() {
    let dir = tempfile::tempdir().unwrap();
    let frames = 4096 * 2 + 1234;
    let input: Vec<f32> = signal(frames, 2, 24).iter().map(|&v| v as f32 / 8_388_608.0).collect();
    let path = dir.path().join("sound.flac");
    let mut w = FlacWriter::create(&path, 48_000, 2, 24, 4096).unwrap();
    for chunk in input.chunks(3000 * 2) {
        w.write_f32(chunk).unwrap();
    }
    w.finish().unwrap();
    let (t, got) = played(&path);
    assert_eq!(samples_long(&t, 48_000), frames as i64, "its length");
    assert_eq!(got.len(), input.len(), "every sample");
    assert!(got == input, "lossless means the same numbers back");
}
