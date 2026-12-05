//! VideoToolbox's decoders on clips VideoToolbox's own encoder makes (macOS): pictures in
//! presentation order out of B-frames, a reset for a seek, 10-bit kept as P010 when asked,
//! ProRes against Lightair's software ProRes decoder, and VP9 from a Matroska track that has no
//! codec private data.

use lightair_encode::encoder::{InputFormat, VideoSettings};
use lightair_encode::{Color, Container, ProRes, VideoCodec, VideoFormat};
use lightair_media::Packet;
use lightair_media::decode::{PixelFormat, VideoFrame, VideoOptions, apple, soft};

use crate::clips::{self, Clip, cpu, mean_diff, samples, which};
use crate::vt::{self, PlaneMut, luma8};

const W: usize = 192;
const H: usize = 108;

fn cpu_options(keep_depth: bool) -> VideoOptions {
    VideoOptions { gpu: false, keep_depth }
}

/// Runs a clip's packets through VideoToolbox.
fn decode_vt(clip: &Clip, options: VideoOptions) -> Vec<VideoFrame> {
    let mut d = apple::video_decoder(&clip.track, options).expect("VideoToolbox decodes it");
    run(&mut *d, &clip.packets)
}

fn run(d: &mut dyn lightair_media::decode::VideoDecoder, packets: &[Packet]) -> Vec<VideoFrame> {
    let mut out = Vec::new();
    for p in packets {
        d.send(p).unwrap();
        while let Some(f) = d.receive().unwrap() {
            out.push(f);
        }
    }
    d.flush().unwrap();
    while let Some(f) = d.receive().unwrap() {
        out.push(f);
    }
    out
}

fn bframes(codec: VideoCodec, frames: usize, gop: u32) -> Option<Clip> {
    let mut s = VideoSettings::recording(codec, W as u32, H as u32, 30, 4000);
    s.keyframe_interval_s = gop as f32 / 30.0;
    s.realtime = false;
    let packets = vt::encode(s, frames, |i, planes| vt::grey_bgra(i, planes, W))?;
    assert!(
        packets.iter().any(|p| p.dts_ns != p.pts_ns),
        "the test needs B-frames: decode times differ from shown times"
    );
    let dir = tempfile::tempdir().unwrap();
    let container = if matches!(codec, VideoCodec::H264) { Container::Mp4 } else { Container::Mov };
    let clip = vt::file(dir.path(), "b.mp4", container, &packets);
    Some(clip)
}

/// Pictures come out one for one, ascending in time, each the frame whose time it carries.
fn assert_in_presentation_order(clip: &Clip, frames: &[VideoFrame], depth: u8, what: &str) {
    let n = clip.packets.len();
    assert_eq!(frames.len(), n, "{what}: a picture for every packet");
    assert!(frames.windows(2).all(|w| w[0].pts < w[1].pts), "{what}: times only go forward");
    let first = frames[0].pts;
    let step = (frames[1].pts - first) as usize;
    for (k, f) in frames.iter().enumerate() {
        assert_eq!(which(cpu(f), depth), k, "{what}: the picture shown {k}th is frame {k} (at {})", f.pts);
        assert_eq!(f.pts - first, (k * step) as i64, "{what}: evenly spaced");
    }
}

#[test]
fn h264_and_hevc_with_b_frames_come_out_in_presentation_order() {
    for (name, codec) in [("H.264", VideoCodec::H264), ("HEVC", VideoCodec::Hevc { main10: false })] {
        let Some(clip) = bframes(codec, 40, 15) else {
            eprintln!("no {name} encoder here; skipping");
            continue;
        };
        assert!(clip.packets.iter().any(|p| p.dts < p.pts), "{name}: the file decodes pictures before showing them");
        let frames = decode_vt(&clip, cpu_options(false));
        assert_in_presentation_order(&clip, &frames, 8, name);
    }
}

#[test]
fn a_videotoolbox_decoder_reset_for_a_seek_gives_what_a_straight_run_gives() {
    for (name, codec) in [("H.264", VideoCodec::H264), ("HEVC", VideoCodec::Hevc { main10: false })] {
        let Some(clip) = bframes(codec, 40, 15) else { continue };
        let all = decode_vt(&clip, cpu_options(false));
        // the sync sample to land on, well after the first
        let key =
            clip.packets.iter().enumerate().skip(20).find(|(_, p)| p.keyframe).map(|(i, _)| i).expect("a key frame");
        let mut d = apple::video_decoder(&clip.track, cpu_options(false)).unwrap();
        for p in &clip.packets[..key - 3] {
            d.send(p).unwrap();
        }
        d.reset().unwrap();
        assert!(d.receive().unwrap().is_none(), "{name}: nothing held over a reset");
        let after = run(&mut *d, &clip.packets[key..]);
        // the decode order's first packet at the key frame shows from its own time on
        let from = clip.packets[key..].iter().map(|p| p.pts).min().unwrap();
        let want: Vec<&VideoFrame> = all.iter().filter(|f| f.pts >= from).collect();
        assert_eq!(after.len(), want.len(), "{name}: the pictures from the key frame on");
        for (a, b) in after.iter().zip(&want) {
            assert_eq!(a.pts, b.pts, "{name}");
            assert_eq!(cpu(a).planes, cpu(b).planes, "{name}: the picture at {} differs from a straight run's", a.pts);
        }
    }
}

#[test]
fn hevc_main10_comes_out_as_p010_when_precision_is_kept_and_as_nv12_when_not() {
    let mut s = VideoSettings::recording(VideoCodec::Hevc { main10: true }, W as u32, H as u32, 30, 6000);
    s.input = InputFormat::P010;
    s.realtime = false;
    s.keyframe_interval_s = 0.5;
    let fill = |i: usize, planes: &mut [PlaneMut]| {
        // luma at 10 bits in the high bits of 16-bit samples; chroma flat
        for y in 0..H {
            let row = planes[0].row(y);
            for x in 0..W {
                // the 8-bit picture's value with two more bits of ramp below it
                let v10 = ((luma8(i, x, y, W) as u16) << 2) | (x as u16 & 3);
                row[x * 2..x * 2 + 2].copy_from_slice(&(v10 << 6).to_le_bytes());
            }
        }
        for y in 0..H / 2 {
            for sample in planes[1].row(y).as_chunks_mut::<2>().0.iter_mut() {
                sample.copy_from_slice(&(512u16 << 6).to_le_bytes());
            }
        }
    };
    let Some(packets) = vt::encode(s, 12, fill) else {
        eprintln!("no HEVC Main 10 encoder here; skipping");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let clip = vt::file(dir.path(), "m10.mov", Container::Mov, &packets);
    assert_eq!(clip.track.video.as_ref().unwrap().bit_depth, 10);

    let deep = decode_vt(&clip, cpu_options(true));
    assert_eq!(cpu(&deep[0]).format, PixelFormat::P010, "10-bit kept");
    assert_in_presentation_order(&clip, &deep, 16, "HEVC Main 10");
    // the ramp below the blocks, in 10-bit steps: the 8-bit picture's value times four, plus the
    // two extra bits the source had
    let luma = samples(cpu(&deep[3]), 0, 16);
    let want: Vec<u16> = (0..W * H).map(|k| ((luma8(3, k % W, k / W, W) as u16) << 2) | (k % W) as u16 & 3).collect();
    let got: Vec<u16> = luma.iter().map(|&v| v >> 6).collect();
    let d = mean_diff(&got[W * 20..], &want[W * 20..]);
    assert!(d <= 5.0, "luma is {d} ten-bit steps from the source on average");
    assert!(got.iter().any(|&v| v > 255), "samples above 8 bits are there");

    let shallow = decode_vt(&clip, cpu_options(false));
    assert_eq!(cpu(&shallow[0]).format, PixelFormat::Nv12, "8-bit asked for");
    assert_in_presentation_order(&clip, &shallow, 8, "HEVC Main 10 as 8-bit");
}

// ---------------------------------------------------------------------------------------------
// ProRes: Lightair's decoder against Apple's

fn prores_clip(codec: ProRes, alpha: bool) -> Option<Clip> {
    let mut s = VideoSettings::recording(VideoCodec::ProRes(codec), W as u32, H as u32, 30, 0);
    s.allow_reordering = false;
    s.realtime = false;
    s.keyframe_interval_s = 0.0;
    if alpha {
        s.alpha = Some(lightair_encode::AlphaMode::Straight);
    }
    // colour that isn't grey (so chroma is exercised), with a soft alpha ramp and hard edges
    let packets = vt::encode(s, 4, |i, planes| {
        let p = &mut planes[0];
        for y in 0..p.rows {
            let row = p.row(y);
            for x in 0..W {
                let g = luma8(i, x, y, W);
                let a = if !alpha || x >= W * 3 / 4 {
                    255
                } else if x < W / 4 {
                    0
                } else {
                    ((x - W / 4) * 255 / (W / 2)) as u8
                };
                let (r, b) = (g.saturating_add((x % 50) as u8), g.saturating_sub((y % 40) as u8));
                row[x * 4..x * 4 + 4].copy_from_slice(&[b, g, r, a]);
            }
        }
    })?;
    let dir = tempfile::tempdir().unwrap();
    Some(vt::file(dir.path(), "p.mov", Container::Mov, &packets))
}

#[test]
fn prores_422_from_lightairs_decoder_is_within_a_step_of_apples() {
    for kind in [ProRes::Hq, ProRes::Proxy] {
        let Some(clip) = prores_clip(kind, false) else {
            eprintln!("no ProRes encoder here; skipping");
            return;
        };
        let apple_frames = decode_vt(&clip, cpu_options(true));
        let mine = {
            let mut d = soft::video_decoder(&clip.track, cpu_options(true)).unwrap();
            run(&mut *d, &clip.packets)
        };
        assert_eq!(mine.len(), apple_frames.len());
        for (k, (m, a)) in mine.iter().zip(&apple_frames).enumerate() {
            assert_eq!(m.pts, a.pts);
            let (mi, ai) = (cpu(m), cpu(a));
            assert_eq!(mi.format, PixelFormat::Yuv { depth: 10, chroma_shift: (1, 0) }, "{kind:?}");
            assert_eq!(ai.format, PixelFormat::P210, "{kind:?}");
            let luma_m = samples(mi, 0, 10);
            let luma_a: Vec<u16> = samples(ai, 0, 16).iter().map(|&v| v >> 6).collect();
            let worst = luma_m.iter().zip(&luma_a).map(|(&x, &y)| x.abs_diff(y)).max().unwrap();
            assert!(worst <= 1, "{kind:?} picture {k}: luma differs by up to {worst} steps");
            // chroma: Apple's plane holds Cb and Cr interleaved
            let (cw, ch) = (W / 2, H);
            let apple_c = samples_wide(ai, 1, cw * 2, ch);
            for (plane, which_c) in [(1usize, 0usize), (2, 1)] {
                let mine_c = samples(mi, plane, 10);
                let worst = (0..cw * ch)
                    .map(|j| {
                        let theirs = apple_c[(j / cw) * cw * 2 + (j % cw) * 2 + which_c] >> 6;
                        mine_c[j].abs_diff(theirs)
                    })
                    .max()
                    .unwrap();
                assert!(worst <= 1, "{kind:?} picture {k}: chroma plane {plane} differs by up to {worst} steps");
            }
        }
    }
}

/// A plane of 16-bit samples, `cols` per row, whatever its stride.
fn samples_wide(img: &lightair_media::decode::CpuImage, p: usize, cols: usize, rows: usize) -> Vec<u16> {
    let plane = &img.planes[p];
    let mut out = Vec::new();
    for r in 0..rows {
        let row = &plane.data[r * plane.stride..];
        out.extend((0..cols).map(|c| u16::from_le_bytes([row[c * 2], row[c * 2 + 1]])));
    }
    out
}

#[test]
fn prores_4444_alpha_from_lightairs_decoder_is_apples_alpha_exactly_and_its_colour_within_a_step() {
    let Some(clip) = prores_clip(ProRes::P4444, true) else {
        eprintln!("no ProRes 4444 encoder here; skipping");
        return;
    };
    let apple_frames = decode_vt(&clip, cpu_options(true));
    let mine = {
        let mut d = soft::video_decoder(&clip.track, cpu_options(true)).unwrap();
        run(&mut *d, &clip.packets)
    };
    assert_eq!(mine.len(), apple_frames.len());
    for (k, (m, a)) in mine.iter().zip(&apple_frames).enumerate() {
        let (mi, ai) = (cpu(m), cpu(a));
        assert_eq!(mi.format, PixelFormat::Yuva444 { depth: 16 });
        assert_eq!(ai.format, PixelFormat::Yuva444 { depth: 16 });
        let alpha_m = samples(mi, 3, 16);
        assert_eq!(alpha_m, samples(ai, 3, 16), "picture {k}: alpha is Apple's alpha");
        assert!(alpha_m.contains(&0) && alpha_m.contains(&65535), "the test has clear and opaque alpha");
        for p in 0..3 {
            let (x, y) = (samples(mi, p, 16), samples(ai, p, 16));
            let worst = x.iter().zip(&y).map(|(&a, &b)| a.abs_diff(b)).max().unwrap();
            // within one step of the stream's own 12 bits
            assert!(worst <= 16, "picture {k}, plane {p}: up to {worst} sixteen-bit steps apart");
        }
    }
}

// ---------------------------------------------------------------------------------------------
// VP9 in Matroska with no CodecPrivate

#[test]
fn vp9_in_matroska_with_no_codec_private_decodes_through_videotoolbox() {
    let dir = tempfile::tempdir().unwrap();
    let Some(clip) = clips::vp9(dir.path(), "src.mp4", &clips::Spec::new(10, 5)) else { return };
    // the same packets in a Matroska file whose track has no configuration record
    let format = VideoFormat::with_config(VideoCodec::Vp9, 160, 96, (30, 1), Vec::new(), Color::BT709);
    let path = dir.path().join("bare.mkv");
    let spec = lightair_encode::TrackSpec::new(lightair_encode::TrackFormat::Video(format));
    let mut rec = lightair_encode::Recorder::create(&path, Container::Mkv, vec![spec], Default::default()).unwrap();
    let tb = clip.track.timebase;
    for p in &clip.packets {
        let packet = lightair_encode::Packet {
            data: &p.data,
            layout: lightair_encode::NalLayout::Raw,
            pts_ns: tb.to_ns(p.pts),
            dts_ns: tb.to_ns(p.dts),
            keyframe: p.keyframe,
        };
        rec.write(0, packet).unwrap();
    }
    rec.finish().unwrap();
    let bare = clips::read(&path, Vec::new());
    assert!(bare.track.config.is_empty(), "the track has no vpcC: {:?}", bare.track.config);
    let Ok(mut d) = apple::video_decoder(&bare.track, cpu_options(false)) else {
        eprintln!("VideoToolbox has no VP9 decoder here; skipping");
        return;
    };
    let frames = run(&mut *d, &bare.packets);
    assert!(d.name().contains("VideoToolbox"), "decoded by {}", d.name());
    assert_eq!(frames.len(), 10, "every picture, from the first key frame");
    for (k, f) in frames.iter().enumerate() {
        assert_eq!(which(cpu(f), 8), k);
    }
}
