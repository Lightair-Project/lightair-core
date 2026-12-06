//! The software video decoders on streams Lightair's own encoders make in the test (libvpx for
//! VP9, SVT-AV1 for AV1, the `image` crate's JPEG encoder for Motion JPEG): pictures come out
//! once each, at their packet's time, as the number they were made with and close to the
//! source, at the precision asked for, with alpha where a stream has it; and a decoder reset for
//! a seek gives the same pictures as one that ran from the start.

use bytes::Bytes;
use lightair_media::decode::{PixelFormat, VideoFrame, VideoOptions};
use lightair_media::packet::{AudioInfo, Codec, Colour, Rotation, TrackKind, VideoInfo};
use lightair_media::{Packet, Rational, Timebase, Track};

use crate::clips::{self, Clip, Spec, cpu, decode, mean_diff, samples, which};

fn keep() -> VideoOptions {
    VideoOptions { gpu: false, keep_depth: true }
}

fn eight() -> VideoOptions {
    VideoOptions { gpu: false, keep_depth: false }
}

/// Every picture of the clip came out once, at the time of the packet it was shown by, as the
/// frame it was made as, with luma and chroma within `tolerance` (in `depth`-bit steps, on
/// average) of the source.
fn assert_decodes_as_made(clip: &Clip, frames: &[VideoFrame], depth: u8, tolerance: f64, what: &str) {
    let n = clip.source.len();
    assert_eq!(frames.len(), n, "{what}: a picture for every frame");
    let mut times: Vec<i64> = clip.packets.iter().map(|p| p.pts).collect();
    times.sort();
    let got: Vec<i64> = frames.iter().map(|f| f.pts).collect();
    assert_eq!(got, times, "{what}: each picture at its packet's time, in presentation order");
    for (i, f) in frames.iter().enumerate() {
        let img = cpu(f);
        assert_eq!(which(img, depth), i, "{what}: picture {i} is the frame it was made as");
        let src = &clip.source[i];
        for (p, source) in [(0, &src.y), (1, &src.u), (2, &src.v)] {
            let d = mean_diff(&samples(img, p, depth), source);
            assert!(d <= tolerance, "{what}: picture {i}, plane {p} is {d} steps from its source");
        }
    }
}

#[test]
fn vp9_pictures_come_out_once_each_in_presentation_order_close_to_what_was_encoded() {
    let dir = tempfile::tempdir().unwrap();
    let Some(clip) = clips::vp9(dir.path(), "a.mp4", &Spec::new(12, 5)) else { return };
    assert!(clip.packets.iter().filter(|p| p.keyframe).count() >= 3, "key frames at 0, 5 and 10");
    let frames = decode(&clip.track, &clip.packets, eight());
    assert_decodes_as_made(&clip, &frames, 8, 3.0, "VP9");
    assert_eq!(cpu(&frames[0]).format, PixelFormat::Yuv { depth: 8, chroma_shift: (1, 1) });
    assert_eq!((frames[0].image.width, frames[0].image.height), (160, 96));
}

#[test]
fn vp9_ten_bit_keeps_its_precision_and_drops_to_eight_when_asked() {
    let dir = tempfile::tempdir().unwrap();
    let spec = Spec { depth: 10, ..Spec::new(6, 4) };
    let Some(clip) = clips::vp9(dir.path(), "ten.mp4", &spec) else { return };
    let deep = decode(&clip.track, &clip.packets, keep());
    assert_eq!(cpu(&deep[0]).format, PixelFormat::Yuv { depth: 10, chroma_shift: (1, 1) });
    assert_decodes_as_made(&clip, &deep, 10, 10.0, "VP9 10-bit kept");
    let ramp = samples(cpu(&deep[0]), 0, 10);
    assert!(ramp.iter().any(|&v| v > 255), "samples above 8 bits are there, not folded into the low byte");

    let shallow = decode(&clip.track, &clip.packets, eight());
    assert_eq!(cpu(&shallow[0]).format, PixelFormat::Yuv { depth: 8, chroma_shift: (1, 1) });
    for (i, f) in shallow.iter().enumerate() {
        let want: Vec<u16> = clip.source[i].y.iter().map(|&v| (v + 2) >> 2).collect();
        let d = mean_diff(&samples(cpu(f), 0, 8), &want);
        assert!(d <= 3.0, "8-bit from 10-bit: picture {i} luma is {d} steps off the source scaled down");
    }
}

#[test]
fn vp9_alpha_comes_out_with_the_alpha_the_encoder_was_given() {
    let dir = tempfile::tempdir().unwrap();
    let spec = Spec { alpha: true, ..Spec::new(8, 4) };
    let Some(clip) = clips::vp9(dir.path(), "alpha.webm", &spec) else { return };
    assert!(clip.track.video.as_ref().unwrap().alpha, "the track says it has alpha");
    assert!(clip.packets.iter().all(|p| p.alpha.is_some()), "every packet brings its alpha picture");
    let frames = decode(&clip.track, &clip.packets, eight());
    assert_eq!(frames.len(), 8);
    for (i, f) in frames.iter().enumerate() {
        let img = cpu(f);
        assert_eq!(img.format, PixelFormat::YuvaPlanar { depth: 8, chroma_shift: (1, 1) }, "picture {i}");
        assert_eq!(img.planes.len(), 4, "picture {i}: Y, Cb, Cr and alpha");
        assert_eq!(which(img, 8), i);
        let alpha = samples(img, 3, 8);
        let want: Vec<u16> = clip.source[i].a.as_ref().unwrap().iter().map(|&v| v as u16).collect();
        assert_eq!(alpha.len(), 160 * 96);
        let d = mean_diff(&alpha, &want);
        assert!(d <= 2.0, "picture {i}: alpha is {d} steps from the alpha that was encoded");
        // opaque on the left, clear top right, half bottom right
        let at = |x: usize, y: usize| alpha[y * 160 + x];
        assert!(at(20, 40) >= 250 && at(120, 20) <= 5 && at(120, 70).abs_diff(128) <= 6, "picture {i}");
    }
}

fn av1_check(depth: u8) {
    let dir = tempfile::tempdir().unwrap();
    let spec = Spec { depth, ..Spec::new(10, 5) };
    let Some(clip) = clips::av1(dir.path(), "a.mp4", &spec) else { return };
    let frames = decode(&clip.track, &clip.packets, keep());
    let tolerance = if depth == 8 { 3.0 } else { 10.0 };
    assert_decodes_as_made(&clip, &frames, depth, tolerance, &format!("AV1 {depth}-bit"));
    assert_eq!(cpu(&frames[0]).format, PixelFormat::Yuv { depth, chroma_shift: (1, 1) });
}

#[test]
fn av1_eight_bit_pictures_come_out_once_each_in_presentation_order_close_to_what_was_encoded() {
    av1_check(8);
}

#[test]
fn av1_ten_bit_pictures_keep_their_precision() {
    av1_check(10);
}

/// A clip whose stream and file say nothing about colour decodes as unspecified (2/2/2), as the
/// hardware decoders report it, so the one default where pictures are drawn decides: not a
/// default by picture size filled in by the software decoder (BT.601 at this size).
fn assert_untagged_stays_unspecified(clip: &Clip, what: &str) {
    let tagged = clip.track.video.as_ref().unwrap().colour;
    assert_eq!(tagged, Colour::UNSPECIFIED, "{what}: the file says nothing about colour");
    let frames = decode(&clip.track, &clip.packets, eight());
    assert!(!frames.is_empty(), "{what}: pictures");
    for (i, f) in frames.iter().enumerate() {
        assert_eq!(f.image.colour, Colour::UNSPECIFIED, "{what}: picture {i}");
    }
}

#[test]
fn an_untagged_av1_stream_decodes_in_software_as_unspecified_colour() {
    let dir = tempfile::tempdir().unwrap();
    let spec = Spec { untagged: true, ..Spec::new(3, 3) };
    let Some(clip) = clips::av1(dir.path(), "untagged.mp4", &spec) else { return };
    assert_untagged_stays_unspecified(&clip, "AV1");
}

#[test]
fn an_untagged_vp9_stream_decodes_in_software_as_unspecified_colour() {
    let dir = tempfile::tempdir().unwrap();
    let spec = Spec { untagged: true, ..Spec::new(3, 3) };
    let Some(clip) = clips::vp9(dir.path(), "untagged.mp4", &spec) else { return };
    assert_untagged_stays_unspecified(&clip, "VP9");
}

#[test]
fn unspecified_colour_is_drawn_as_bt709_in_hd_and_bt601_below_and_tagged_colour_is_kept() {
    for (w, h) in [(1920, 1080), (1280, 720), (720, 1280)] {
        assert_eq!(Colour::UNSPECIFIED.or_default_for(w, h), Colour::BT709, "{w}x{h}");
    }
    for (w, h) in [(720, 576), (640, 480), (160, 96)] {
        assert_eq!(Colour::UNSPECIFIED.or_default_for(w, h), Colour::BT601, "{w}x{h}");
    }
    let pq = Colour { full_range: true, ..Colour::BT2100_PQ };
    assert_eq!(pq.or_default_for(640, 480), pq, "a tagged colour stays as tagged");
    let only_matrix = Colour { matrix: 9, ..Colour::UNSPECIFIED };
    let filled = only_matrix.or_default_for(1920, 1080);
    assert_eq!((filled.primaries, filled.transfer, filled.matrix), (1, 1, 9), "only what's unspecified is filled");
}

fn video_track(codec: Codec, w: u32, h: u32) -> Track {
    Track {
        index: 0,
        id: 1,
        kind: TrackKind::Video,
        codec,
        config: Bytes::new(),
        alpha_config: None,
        timebase: Timebase::per_second(1000),
        duration: None,
        samples: None,
        video: Some(VideoInfo {
            width: w,
            height: h,
            rotation: Rotation::None,
            flip: false,
            pixel_aspect: Rational { num: 1, den: 1 },
            colour: Colour::UNSPECIFIED,
            frame_rate: None,
            bit_depth: 8,
            chroma_shift: (1, 1),
            alpha: false,
        }),
        audio: None::<AudioInfo>,
        language: None,
        title: None,
        default: true,
    }
}

/// A JPEG of four vertical bars (red, green, blue, grey), `w` by `h`, the red level shifted by
/// `shade` so pictures differ.
fn jpeg_bars(w: u32, h: u32, shade: u8) -> Vec<u8> {
    let mut rgb = Vec::new();
    for _ in 0..h {
        for x in 0..w {
            rgb.extend_from_slice(&match x * 4 / w {
                0 => [200 + shade, 20, 20],
                1 => [20, 200, 20],
                2 => [20, 20, 200],
                _ => [128, 128, 128],
            });
        }
    }
    let mut out = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 95)
        .encode(&rgb, w, h, image::ExtendedColorType::Rgb8)
        .unwrap();
    out
}

#[test]
fn motion_jpeg_pictures_are_the_colours_that_were_encoded_each_at_its_packets_time() {
    let track = video_track(Codec::Mjpeg, 64, 48);
    let packets: Vec<Packet> = (0..3)
        .map(|i| Packet {
            track: 0,
            pts: i * 40,
            dts: i * 40,
            duration: 40,
            keyframe: true,
            data: Bytes::from(jpeg_bars(64, 48, i as u8 * 20)),
            alpha: None,
        })
        .collect();
    let frames = decode(&track, &packets, eight());
    assert_eq!(frames.iter().map(|f| f.pts).collect::<Vec<_>>(), [0, 40, 80]);
    for (i, f) in frames.iter().enumerate() {
        let img = cpu(f);
        assert_eq!((img.format, img.width, img.height), (PixelFormat::Rgba8, 64, 48));
        let px = |x: usize| {
            let o = 24 * img.planes[0].stride + x * 4;
            let d = &img.planes[0].data[o..o + 4];
            [d[0], d[1], d[2], d[3]]
        };
        // the middle of each bar
        for (x, want) in [(8, [200 + i as u8 * 20, 20, 20]), (24, [20, 200, 20]), (40, [20, 20, 200]), (56, [128; 3])] {
            let got = px(x);
            assert!(
                got[..3].iter().zip(want).all(|(&g, w)| g.abs_diff(w) <= 12) && got[3] == 255,
                "picture {i}, column {x}: {got:?}, wanted {want:?}"
            );
        }
    }
}

#[test]
fn a_damaged_motion_jpeg_picture_is_an_error_not_a_panic_and_the_next_one_still_decodes() {
    let track = video_track(Codec::Mjpeg, 64, 48);
    let mut d = lightair_media::decode::soft::video_decoder(&track, eight()).unwrap();
    let packet = |data: Vec<u8>| Packet {
        track: 0,
        pts: 0,
        dts: 0,
        duration: 40,
        keyframe: true,
        data: Bytes::from(data),
        alpha: None,
    };
    assert!(d.send(&packet(vec![0xFF, 0xD8, 0xFF, 0x00, 1, 2, 3])).is_err());
    d.send(&packet(jpeg_bars(64, 48, 0))).unwrap();
    assert!(d.receive().unwrap().is_some());
}

/// Decodes every packet, then again with a decoder that is reset in the middle of a run and
/// continues at a later key frame, as the reader does for a seek: what it gives from there on
/// must be exactly what the whole run gave.
fn assert_reset_for_a_seek_changes_nothing(clip: &Clip, what: &str) {
    let all = decode(&clip.track, &clip.packets, keep());
    let key =
        clip.packets.iter().enumerate().skip(4).find(|(_, p)| p.keyframe).map(|(i, _)| i).expect("a later key frame");
    let mut d = lightair_media::decode::soft::video_decoder(&clip.track, keep()).unwrap();
    for p in &clip.packets[..key - 1] {
        d.send(p).unwrap();
    }
    d.reset().unwrap();
    assert!(d.receive().unwrap().is_none(), "{what}: nothing held over a reset");
    let mut after = Vec::new();
    for p in &clip.packets[key..] {
        d.send(p).unwrap();
        while let Some(f) = d.receive().unwrap() {
            after.push(f);
        }
    }
    d.flush().unwrap();
    while let Some(f) = d.receive().unwrap() {
        after.push(f);
    }
    let first_time = clip.packets[key..].iter().map(|p| p.pts).min().unwrap();
    let want: Vec<&VideoFrame> = all.iter().filter(|f| f.pts >= first_time).collect();
    assert_eq!(after.len(), want.len(), "{what}: the pictures from the key frame on");
    for (a, b) in after.iter().zip(&want) {
        assert_eq!(a.pts, b.pts, "{what}");
        assert_eq!(
            cpu(a).planes,
            cpu(b).planes,
            "{what}: the picture at {} is not the one a straight run gives",
            a.pts
        );
    }
}

#[test]
fn a_vp9_decoder_reset_for_a_seek_gives_the_pictures_a_straight_run_gives() {
    let dir = tempfile::tempdir().unwrap();
    let Some(clip) = clips::vp9(dir.path(), "seek.mp4", &Spec::new(12, 5)) else { return };
    assert_reset_for_a_seek_changes_nothing(&clip, "VP9");
}

#[test]
fn an_av1_decoder_reset_for_a_seek_gives_the_pictures_a_straight_run_gives() {
    let dir = tempfile::tempdir().unwrap();
    let Some(clip) = clips::av1(dir.path(), "seek.mp4", &Spec::new(12, 5)) else { return };
    assert_reset_for_a_seek_changes_nothing(&clip, "AV1");
}

#[allow(dead_code)]
fn unused(_: &VideoFrame) {}
