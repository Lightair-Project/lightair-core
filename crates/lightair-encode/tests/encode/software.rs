//! The software encoders as an export uses them: VP9 (8 and 10-bit, with alpha) into WebM and
//! AV1 (8 and 10-bit) into MP4, read and decoded by Lightair's own reader, whose pictures must
//! be the ones encoded (close by PSNR, in order, the alpha plane kept); FFV1 into Matroska,
//! whose pictures must come back bit for bit (decoded by FFmpeg, as Lightair has no FFV1
//! decoder; skipped without FFmpeg). Each skips when its library isn't in this build.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};

use lightair_encode::encoder::{EncodedVideo, InputFormat, VideoOutput, VideoSettings};
use lightair_encode::software::{av1, ffv1, vp9};
use lightair_encode::{
    AlphaMode, Color, Container, NalLayout, Packet as EncPacket, Recorder, TrackFormat, TrackSpec, VideoCodec,
};
use lightair_media::decode::{PixelFormat, Pixels, Plane, VideoFrame, VideoOptions, video_decoder};
use lightair_media::{Codec, TrackKind};

use crate::support::{self, open, read_all, track};

const W: usize = 64;
const H: usize = 64;
const FRAMES: usize = 10;

/// One test picture at `depth` bits: smooth gradients (what a codec keeps well) and a bright
/// block that moves 4 pixels a frame (so frames can't be mistaken for one another); a hard-edged
/// alpha ramp when asked for.
struct Picture {
    y: Vec<u16>,
    u: Vec<u16>,
    v: Vec<u16>,
    a: Vec<u16>,
}

fn picture(i: usize, depth: u8) -> Picture {
    let deep = |v8: usize, fine: usize| -> u16 { if depth == 8 { v8 as u16 } else { (v8 * 4 + fine % 4) as u16 } };
    let mut y = Vec::with_capacity(W * H);
    let mut a = Vec::with_capacity(W * H);
    for r in 0..H {
        for c in 0..W {
            let block = (4 * i..4 * i + 10).contains(&c) && (20..30).contains(&r);
            y.push(deep(if block { 225 } else { 30 + c * 2 + r + 3 * i }, c + 2 * r));
            a.push(deep(((c as i32 - 24) * 16).clamp(0, 255) as usize, 0));
        }
    }
    let (cw, ch) = (W / 2, H / 2);
    let u = (0..cw * ch).map(|k| deep(100 + k % cw, k)).collect();
    let v = (0..cw * ch).map(|k| deep(170 - k / cw, k + 1)).collect();
    Picture { y, u, v, a }
}

fn bytes8(v: &[u16]) -> Vec<u8> {
    v.iter().map(|&s| s as u8).collect()
}

fn frame_ns(i: usize) -> i64 {
    i as i64 * 1_000_000_000 / 30
}

fn settings(codec: VideoCodec, ten_bit: bool, alpha: bool) -> VideoSettings {
    let mut s = VideoSettings::recording(codec, W as u32, H as u32, 30, 2_000);
    s.realtime = false;
    s.allow_reordering = false;
    s.quality = Some(0.9);
    s.keyframe_interval_s = 0.25;
    s.input = if ten_bit { InputFormat::P010 } else { InputFormat::Nv12 };
    s.alpha = alpha.then_some(AlphaMode::Straight);
    s
}

type Packets = Arc<Mutex<Vec<EncodedVideo>>>;

fn sink(into: &Packets) -> lightair_encode::encoder::VideoSink {
    let into = into.clone();
    Box::new(move |o| {
        if let VideoOutput::Packet(p) = o {
            into.lock().unwrap().push(p);
        }
    })
}

/// `FRAMES` pictures through VP9 into a WebM; `None` when this build has no libvpx.
fn vp9_webm(dir: &Path, depth: u8, alpha: bool) -> Option<PathBuf> {
    if !lightair_vpx::AVAILABLE {
        eprintln!("no libvpx in this build; skipping");
        return None;
    }
    let packets: Packets = Arc::default();
    let alphas: Arc<Mutex<HashMap<i64, Vec<u8>>>> = Arc::default();
    let alpha_sink: Option<vp9::AlphaSink> = alpha.then(|| {
        let alphas = alphas.clone();
        Box::new(move |pts, data| {
            alphas.lock().unwrap().insert(pts, data);
        }) as vp9::AlphaSink
    });
    let options = vp9::Options { cpu_used: 5, threads: 1, tile_columns: 0, lag_in_frames: 0, pass: Default::default() };
    let enc = vp9::Encoder::new(settings(VideoCodec::Vp9, depth == 10, alpha), options, sink(&packets), alpha_sink)
        .expect("libvpx is linked");
    for i in 0..FRAMES {
        let p = picture(i, depth);
        let (y, u, v, a) = (bytes8(&p.y), bytes8(&p.u), bytes8(&p.v), bytes8(&p.a));
        let frame = match (depth, alpha) {
            (10, _) => vp9::Frame::I42010 { y: &p.y, u: &p.u, v: &p.v, y_stride: W, uv_stride: W / 2 },
            (_, true) => vp9::Frame::I420A { y: &y, u: &u, v: &v, a: &a, y_stride: W, uv_stride: W / 2, a_stride: W },
            _ => vp9::Frame::I420 { y: &y, u: &u, v: &v, y_stride: W, uv_stride: W / 2 },
        };
        enc.encode(frame, frame_ns(i), false).unwrap();
    }
    enc.finish().unwrap();
    let packets = packets.lock().unwrap().clone();
    let alphas = alphas.lock().unwrap().clone();
    let path = dir.join(format!("vp9-{depth}-{alpha}.webm"));
    let format = packets[0].format.clone().expect("the first picture carries the format");
    let mut rec = Recorder::create(
        &path,
        Container::WebM,
        vec![TrackSpec::new(TrackFormat::Video((*format).clone()))],
        support::options(),
    )
    .unwrap();
    for p in &packets {
        match alphas.get(&p.pts_ns).filter(|_| alpha) {
            Some(a) => rec.write_with_alpha(0, p.packet(), a).unwrap(),
            None => rec.write(0, p.packet()).unwrap(),
        }
    }
    rec.finish().unwrap();
    Some(path)
}

/// `FRAMES` pictures through SVT-AV1 into an MP4; `None` when this build has no SVT-AV1.
fn av1_mp4(dir: &Path, depth: u8) -> Option<PathBuf> {
    if !lightair_svtav1::AVAILABLE {
        eprintln!("no SVT-AV1 in this build; skipping");
        return None;
    }
    let packets: Packets = Arc::default();
    let options = av1::Options { speed: 10, threads: 1, ..av1::Options::default() };
    let enc = av1::Encoder::new(settings(VideoCodec::Av1, depth == 10, false), options, sink(&packets))
        .expect("SVT-AV1 is linked");
    for i in 0..FRAMES {
        let p = picture(i, depth);
        let (y, u, v) = (bytes8(&p.y), bytes8(&p.u), bytes8(&p.v));
        let frame = if depth == 10 {
            av1::Frame::I42010 { y: &p.y, u: &p.u, v: &p.v, y_stride: W, uv_stride: W / 2 }
        } else {
            av1::Frame::I420 { y: &y, u: &u, v: &v, y_stride: W, uv_stride: W / 2 }
        };
        enc.encode(frame, frame_ns(i), false).unwrap();
    }
    enc.finish().unwrap();
    let packets = packets.lock().unwrap().clone();
    let format = packets[0].format.clone().expect("the first picture carries the format");
    let path = dir.join(format!("av1-{depth}.mp4"));
    let spec = TrackSpec::new(TrackFormat::Video((*format).clone()));
    let mut rec = Recorder::create(&path, Container::Mp4, vec![spec], support::options()).unwrap();
    for p in &packets {
        rec.write(0, p.packet()).unwrap();
    }
    rec.finish().unwrap();
    Some(path)
}

/// A decoded picture's luma and alpha as samples at its depth, and its chroma planes' means.
struct Decoded {
    depth: u8,
    y: Vec<u16>,
    a: Option<Vec<u16>>,
    cb: f64,
    cr: f64,
}

fn samples(p: &Plane, w: usize, h: usize, wide: bool, shift: u32) -> Vec<u16> {
    let mut out = Vec::with_capacity(w * h);
    for r in 0..h {
        let row = &p.data[r * p.stride..];
        for c in 0..w {
            out.push(if wide { u16::from_le_bytes([row[2 * c], row[2 * c + 1]]) >> shift } else { row[c] as u16 });
        }
    }
    out
}

fn mean(v: &[u16]) -> f64 {
    v.iter().map(|&s| s as f64).sum::<f64>() / v.len() as f64
}

fn decoded(f: &VideoFrame) -> Decoded {
    let Pixels::Cpu(img) = &f.image.pixels else { panic!("a picture in memory") };
    let (w, h) = (img.width as usize, img.height as usize);
    let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
    let p = &img.planes;
    match img.format {
        PixelFormat::Yuv { depth, chroma_shift: (1, 1) } | PixelFormat::YuvaPlanar { depth, chroma_shift: (1, 1) } => {
            let wide = depth > 8;
            Decoded {
                depth,
                y: samples(&p[0], w, h, wide, 0),
                a: matches!(img.format, PixelFormat::YuvaPlanar { .. }).then(|| samples(&p[3], w, h, wide, 0)),
                cb: mean(&samples(&p[1], cw, ch, wide, 0)),
                cr: mean(&samples(&p[2], cw, ch, wide, 0)),
            }
        }
        PixelFormat::Nv12 | PixelFormat::P010 => {
            let (wide, depth, shift) = if img.format == PixelFormat::P010 { (true, 10, 6) } else { (false, 8, 0) };
            let both = samples(&p[1], cw * 2, ch, wide, shift);
            let cb: Vec<u16> = both.iter().step_by(2).copied().collect();
            let cr: Vec<u16> = both.iter().skip(1).step_by(2).copied().collect();
            Decoded { depth, y: samples(&p[0], w, h, wide, shift), a: None, cb: mean(&cb), cr: mean(&cr) }
        }
        other => panic!("a decoder gave {other:?}"),
    }
}

/// Every picture of a file's video, decoded in presentation order at its own depth.
fn decode_all(path: &Path) -> Vec<Decoded> {
    let mut d = open(path);
    let t = track(&*d, TrackKind::Video);
    d.select(&[t.index]);
    let mut dec = video_decoder(&t, VideoOptions { gpu: false, keep_depth: true }).expect("a decoder");
    let mut out = Vec::new();
    for p in read_all(&mut *d) {
        dec.send(&p).unwrap();
        while let Some(f) = dec.receive().unwrap() {
            out.push(decoded(&f));
        }
    }
    dec.flush().unwrap();
    while let Some(f) = dec.receive().unwrap() {
        out.push(decoded(&f));
    }
    out
}

fn psnr(want: &[u16], got: &[u16], depth: u8) -> f64 {
    let max = ((1u32 << depth) - 1) as f64;
    let se: f64 = want.iter().zip(got).map(|(&a, &b)| (a as f64 - b as f64).powi(2)).sum();
    10.0 * (max * max / (se / want.len() as f64).max(1e-9)).log10()
}

/// Each decoded picture against the one encoded at its place: luma by PSNR, chroma by its mean.
/// 35 dB is far below what quality 0.9 gives these gradients (about 45 dB and up) and far above
/// what a frame out of order, a misread plane or a wrong stride leave (under 25 dB); chroma means
/// within 2% of the range catch planes swapped or dropped.
fn assert_close(what: &str, got: &[Decoded], depth: u8) {
    assert_eq!(got.len(), FRAMES, "{what}: every picture comes back");
    for (i, d) in got.iter().enumerate() {
        let p = picture(i, depth);
        assert_eq!(d.depth, depth, "{what}: frame {i} decoded at its own depth");
        let db = psnr(&p.y, &d.y, depth);
        assert!(db > 35.0, "{what}: frame {i}'s luma at {db:.1} dB");
        let tolerance = ((1u32 << depth) as f64) * 0.02;
        assert!((d.cb - mean(&p.u)).abs() < tolerance, "{what}: frame {i}'s Cb {} against {}", d.cb, mean(&p.u));
        assert!((d.cr - mean(&p.v)).abs() < tolerance, "{what}: frame {i}'s Cr {} against {}", d.cr, mean(&p.v));
    }
}

/// How many of a 10-bit picture's luma samples aren't a multiple of 4 (an 8-bit picture
/// stretched to 10 bits has none).
fn fine_share(y: &[u16]) -> f64 {
    y.iter().filter(|&&s| s % 4 != 0).count() as f64 / y.len() as f64
}

#[test]
fn vp9_in_webm_decodes_to_the_pictures_encoded() {
    let dir = tempfile::tempdir().unwrap();
    let Some(path) = vp9_webm(dir.path(), 8, false) else { return };
    assert_eq!(track(&*open(&path), TrackKind::Video).codec, Codec::Vp9);
    assert_close("VP9", &decode_all(&path), 8);
}

#[test]
fn ten_bit_vp9_keeps_its_ten_bits() {
    let dir = tempfile::tempdir().unwrap();
    let Some(path) = vp9_webm(dir.path(), 10, false) else { return };
    let got = decode_all(&path);
    assert_close("VP9 10-bit", &got, 10);
    let share = fine_share(&got[0].y);
    assert!(share > 0.5, "only {:.0}% of samples use the low bits", share * 100.0);
}

#[test]
fn vp9_with_alpha_keeps_its_alpha_plane_edges_and_all() {
    let dir = tempfile::tempdir().unwrap();
    let Some(path) = vp9_webm(dir.path(), 8, true) else { return };
    assert!(track(&*open(&path), TrackKind::Video).video.unwrap().alpha, "the track says it has alpha");
    let got = decode_all(&path);
    assert_close("VP9 with alpha", &got, 8);
    for (i, d) in got.iter().enumerate() {
        let a = d.a.as_ref().unwrap_or_else(|| panic!("frame {i} came out without its alpha"));
        let want = picture(i, 8).a;
        let db = psnr(&want, a, 8);
        assert!(db > 35.0, "frame {i}'s alpha at {db:.1} dB");
        // well inside the clear and the solid parts, nothing leaks
        for r in 0..H {
            assert!(
                a[r * W + 8] <= 3 && a[r * W + 56] >= 252,
                "frame {i}, row {r}: {} and {}",
                a[r * W + 8],
                a[r * W + 56]
            );
        }
    }
}

#[test]
fn av1_in_mp4_decodes_to_the_pictures_encoded_at_8_and_10_bits() {
    let dir = tempfile::tempdir().unwrap();
    for depth in [8u8, 10] {
        let Some(path) = av1_mp4(dir.path(), depth) else { return };
        let t = track(&*open(&path), TrackKind::Video);
        assert_eq!(
            (t.codec.clone(), t.video.as_ref().unwrap().bit_depth),
            (Codec::Av1, depth),
            "the av1C says the depth"
        );
        let got = decode_all(&path);
        assert_close(&format!("AV1 {depth}-bit"), &got, depth);
        if depth == 10 {
            let share = fine_share(&got[0].y);
            assert!(share > 0.5, "only {:.0}% of samples use the low bits", share * 100.0);
        }
    }
}

/// FFmpeg's decode of a file's video as raw `pix_fmt` bytes.
fn ffmpeg_raw(ffmpeg: &Path, path: &Path, pix_fmt: &str) -> Vec<u8> {
    let out = Command::new(ffmpeg)
        .args(["-v", "error", "-i"])
        .arg(path)
        .args(["-f", "rawvideo", "-pix_fmt", pix_fmt, "-"])
        .output()
        .unwrap();
    assert!(out.status.success() && out.stderr.is_empty(), "FFmpeg: {}", String::from_utf8_lossy(&out.stderr));
    out.stdout
}

#[test]
fn ffv1_in_matroska_is_lossless_in_ycbcr_deep_ycbcr_and_rgba() {
    let dir = tempfile::tempdir().unwrap();
    let rgba = |i: usize| -> Vec<u8> {
        let p = picture(i, 8);
        (0..W * H).flat_map(|k| [p.y[k] as u8, (k % 251) as u8, (255 - p.y[k]) as u8, p.a[k] as u8]).collect()
    };
    type Case = (&'static str, ffv1::Options, &'static str);
    let cases: [Case; 3] = [
        ("4:2:0 8-bit", ffv1::Options::ycbcr(W as u32, H as u32, 8, ffv1::Chroma::C420), "yuv420p"),
        ("4:2:0 10-bit", ffv1::Options::ycbcr(W as u32, H as u32, 10, ffv1::Chroma::C420), "yuv420p10le"),
        ("RGBA", ffv1::Options::rgba(W as u32, H as u32, 8), "rgba"),
    ];
    for (what, opts, pix_fmt) in cases {
        let ten = opts.bit_depth == 10;
        let is_rgba = pix_fmt == "rgba";
        let enc = ffv1::Encoder::new(opts).unwrap();
        let path = dir.path().join(format!("{pix_fmt}.mkv"));
        let spec = TrackSpec::new(TrackFormat::Video(enc.format((30, 1), Color::BT709)));
        let mut rec = Recorder::create(&path, Container::Mkv, vec![spec], support::options()).unwrap();
        let mut raw = Vec::new();
        let mut out = Vec::new();
        for i in 0..4 {
            let p = picture(i, if ten { 10 } else { 8 });
            if is_rgba {
                let px = rgba(i);
                enc.encode(&ffv1::Input::Rgba8 { data: &px, stride: W * 4 }, &mut out).unwrap();
                raw.extend_from_slice(&px);
            } else if ten {
                let plane = |data, stride| Some(ffv1::PlaneRef::U16 { data, stride });
                let planes = [plane(&p.y[..], W), plane(&p.u[..], W / 2), plane(&p.v[..], W / 2), None];
                enc.encode(&ffv1::Input::Planar { planes }, &mut out).unwrap();
                raw.extend(p.y.iter().chain(&p.u).chain(&p.v).flat_map(|s| s.to_le_bytes()));
            } else {
                let (y, u, v) = (bytes8(&p.y), bytes8(&p.u), bytes8(&p.v));
                let plane = |data, stride| Some(ffv1::PlaneRef::U8 { data, stride });
                let planes = [plane(&y[..], W), plane(&u[..], W / 2), plane(&v[..], W / 2), None];
                enc.encode(&ffv1::Input::Planar { planes }, &mut out).unwrap();
                raw.extend(y.iter().chain(&u).chain(&v));
            }
            rec.write(0, EncPacket::video(&out, NalLayout::Raw, frame_ns(i), true)).unwrap();
        }
        rec.finish().unwrap();

        // what Lightair reads: FFV1 with the encoder's configuration record, every picture a key
        let mut d = open(&path);
        let t = track(&*d, TrackKind::Video);
        assert_eq!((&t.codec, t.config.as_ref()), (&Codec::Ffv1, enc.config_record()), "{what}");
        let packets = read_all(&mut *d);
        assert!(packets.len() == 4 && packets.iter().all(|p| p.keyframe), "{what}: four intra pictures");

        let Some(ffmpeg) = support::ffmpeg() else {
            eprintln!("FFmpeg isn't installed: FFV1's decode not checked");
            continue;
        };
        let decoded = ffmpeg_raw(&ffmpeg, &path, pix_fmt);
        assert_eq!(decoded.len(), raw.len(), "{what}: four whole pictures");
        assert!(decoded == raw, "{what}: every sample back exactly");
    }
}
