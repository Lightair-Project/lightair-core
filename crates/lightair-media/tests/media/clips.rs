//! Clips the decoder tests make with Lightair's own encoders (libvpx, SVT-AV1): pictures that
//! carry their own number, encoded, written to a file by lightair-encode's writer and read back
//! by the demuxer, so a decoder gets the track and packets a real file gives it. An encoder
//! that isn't linked into this build gives `None`, and the test says so and ends.

#![allow(dead_code)]

use std::path::Path;
use std::sync::{Arc, Mutex};

use lightair_encode::encoder::{EncodedVideo, InputFormat, VideoOutput, VideoSettings};
use lightair_encode::software::{av1, vp9};
use lightair_encode::{AlphaMode, Color, Container, Recorder, RecorderOptions, TrackFormat, TrackSpec, VideoCodec};
use lightair_media::decode::soft;
use lightair_media::decode::{CpuImage, Pixels, VideoFrame, VideoOptions};
use lightair_media::{Packet, Track};

pub const FPS: u32 = 30;
pub const FRAME_NS: i64 = 1_000_000_000 / FPS as i64;

/// One source picture at its own precision (`depth` bits in the low bits of each sample).
#[derive(Clone)]
pub struct Picture {
    pub w: usize,
    pub h: usize,
    pub depth: u8,
    pub y: Vec<u16>,
    pub u: Vec<u16>,
    pub v: Vec<u16>,
    pub a: Option<Vec<u8>>,
}

/// Picture `i`: its number in binary as eight dark or light blocks along the top (8 px wide
/// each), a luma ramp below and a mid-grey band, chroma off-centre and varying with `i`. Lossy
/// coding blurs the blocks' edges, never a block's middle.
pub fn picture(i: usize, w: usize, h: usize, depth: u8, alpha: bool) -> Picture {
    let up = |v: u32| (v << (depth - 8)) as u16;
    let mut y = vec![0u16; w * h];
    for row in 0..h {
        for x in 0..w {
            y[row * w + x] = if row < 16 {
                up(if i >> (x / 8 % 8) & 1 == 1 { 200 } else { 40 })
            } else {
                // a ramp from 60 to 180 in 8-bit terms, with the 10-bit steps in between
                let v8 = 60.0 + 120.0 * x as f64 / w as f64;
                (v8 * (1u32 << (depth - 8)) as f64) as u16
            };
        }
    }
    let (cw, ch) = (w / 2, h / 2);
    let u = vec![up(110 + (i as u32 % 8)); cw * ch];
    let v = vec![up(150 - (i as u32 % 8)); cw * ch];
    let a = alpha.then(|| {
        let mut a = vec![255u8; w * h];
        for row in 0..h {
            for x in 0..w {
                a[row * w + x] = match (x < w / 2, row < h / 2) {
                    (true, _) => 255,
                    (false, true) => 0,
                    (false, false) => 128,
                };
            }
        }
        a
    });
    Picture { w, h, depth, y, u, v, a }
}

/// A clip: what the encoder was given and what the file's demuxer gives back.
pub struct Clip {
    pub source: Vec<Picture>,
    pub track: Track,
    pub packets: Vec<Packet>,
}

pub struct Spec {
    pub w: usize,
    pub h: usize,
    pub frames: usize,
    /// A key frame every this many frames.
    pub gop: u32,
    pub depth: u8,
    pub alpha: bool,
    /// Look-ahead and hidden reference frames (VP9), or a hierarchy of frames (AV1).
    pub reorder: bool,
    /// SVT-AV1's film-grain strength (0: none).
    pub film_grain: u32,
    /// Pseudo-random luma noise of up to this many steps (8-bit), for streams with grain.
    pub noise: u16,
    /// No colour in the stream or the file: primaries, transfer and matrix all unspecified (2).
    pub untagged: bool,
}

impl Spec {
    pub fn new(frames: usize, gop: u32) -> Spec {
        Spec {
            w: 160,
            h: 96,
            frames,
            gop,
            depth: 8,
            alpha: false,
            reorder: true,
            film_grain: 0,
            noise: 0,
            untagged: false,
        }
    }
}

fn settings(codec: VideoCodec, s: &Spec) -> VideoSettings {
    let mut v = VideoSettings::streaming(codec, s.w as u32, s.h as u32, FPS, 4000);
    v.realtime = false;
    v.allow_reordering = s.reorder;
    v.keyframe_interval_s = s.gop as f32 / FPS as f32;
    v.quality = Some(0.95);
    if s.depth > 8 {
        v.input = InputFormat::P010;
    }
    if s.alpha {
        v.alpha = Some(AlphaMode::Straight);
    }
    if s.untagged {
        v.color = Color { primaries: 2, transfer: 2, matrix: 2, full_range: false };
    }
    v
}

type Alphas = Vec<(i64, Vec<u8>)>;
type Packets = Arc<Mutex<Vec<EncodedVideo>>>;

fn sink(into: &Packets) -> Box<dyn FnMut(VideoOutput) + Send> {
    let into = into.clone();
    Box::new(move |o| {
        if let VideoOutput::Packet(p) = o {
            into.lock().unwrap().push(p);
        }
    })
}

fn frame8<'a>(p: &'a Picture, planes: &'a [Vec<u8>; 4]) -> vp9::Frame<'a> {
    let (cw, w) = (p.w / 2, p.w);
    match &p.a {
        Some(_) => vp9::Frame::I420A {
            y: &planes[0],
            u: &planes[1],
            v: &planes[2],
            a: &planes[3],
            y_stride: w,
            uv_stride: cw,
            a_stride: w,
        },
        None => vp9::Frame::I420 { y: &planes[0], u: &planes[1], v: &planes[2], y_stride: w, uv_stride: cw },
    }
}

fn bytes(p: &Picture) -> [Vec<u8>; 4] {
    let b = |s: &[u16]| s.iter().map(|&v| v as u8).collect::<Vec<u8>>();
    [b(&p.y), b(&p.u), b(&p.v), p.a.clone().unwrap_or_default()]
}

/// A VP9 clip (8 or 10-bit, with alpha when asked), `None` without libvpx.
pub fn vp9(dir: &Path, name: &str, s: &Spec) -> Option<Clip> {
    if !lightair_vpx::AVAILABLE {
        eprintln!("no libvpx in this build; skipping");
        return None;
    }
    let got: Packets = Arc::default();
    let alphas: Arc<Mutex<Alphas>> = Arc::default();
    let a = alphas.clone();
    let alpha_sink: Option<vp9::AlphaSink> = s.alpha.then(|| Box::new(move |t, d| a.lock().unwrap().push((t, d))) as _);
    let options = vp9::Options { cpu_used: 5, threads: 1, tile_columns: 0, lag_in_frames: 8, pass: Default::default() };
    let enc = vp9::Encoder::new(settings(VideoCodec::Vp9, s), options, sink(&got), alpha_sink).ok()?;
    let source: Vec<Picture> = (0..s.frames).map(|i| picture(i, s.w, s.h, s.depth, s.alpha)).collect();
    for (i, p) in source.iter().enumerate() {
        let pts = i as i64 * FRAME_NS;
        if s.depth > 8 {
            let frame = vp9::Frame::I42010 { y: &p.y, u: &p.u, v: &p.v, y_stride: s.w, uv_stride: s.w / 2 };
            enc.encode(frame, pts, false).unwrap();
        } else {
            let planes = bytes(p);
            enc.encode(frame8(p, &planes), pts, false).unwrap();
        }
    }
    enc.finish().unwrap();
    let packets = got.lock().unwrap().clone();
    assert_eq!(packets.len(), s.frames, "a packet for each frame");
    let alphas = alphas.lock().unwrap().clone();
    let container = if s.alpha { Container::WebM } else { Container::Mp4 };
    Some(file(dir, name, container, source, &packets, &alphas))
}

/// An AV1 clip (8 or 10-bit), `None` without SVT-AV1.
pub fn av1(dir: &Path, name: &str, s: &Spec) -> Option<Clip> {
    if !lightair_svtav1::AVAILABLE {
        eprintln!("no SVT-AV1 in this build; skipping");
        return None;
    }
    let got: Packets = Arc::default();
    let options = av1::Options { speed: 10, threads: 1, film_grain: s.film_grain, ..Default::default() };
    let enc = av1::Encoder::new(settings(VideoCodec::Av1, s), options, sink(&got)).ok()?;
    let source: Vec<Picture> =
        (0..s.frames).map(|i| picture(i, s.w, s.h, s.depth, false)).map(|p| noisy(p, s.noise)).collect();
    for (i, p) in source.iter().enumerate() {
        let pts = i as i64 * FRAME_NS;
        if s.depth > 8 {
            let frame = av1::Frame::I42010 { y: &p.y, u: &p.u, v: &p.v, y_stride: s.w, uv_stride: s.w / 2 };
            enc.encode(frame, pts, false).unwrap();
        } else {
            let planes = bytes(p);
            enc.encode(frame8(p, &planes), pts, false).unwrap();
        }
    }
    enc.finish().unwrap();
    let packets = got.lock().unwrap().clone();
    assert_eq!(packets.len(), s.frames, "a packet for each frame");
    Some(file(dir, name, Container::Mp4, source, &packets, &[]))
}

/// Writes the packets to a file (with each alpha stream packet beside its colour packet) and
/// reads it back.
pub fn file(
    dir: &Path,
    name: &str,
    container: Container,
    source: Vec<Picture>,
    packets: &[EncodedVideo],
    alphas: &[(i64, Vec<u8>)],
) -> Clip {
    let format = packets[0].format.clone().expect("the first picture carries the format");
    let spec = TrackSpec::new(TrackFormat::Video((*format).clone()));
    let path = dir.join(name);
    let mut rec = Recorder::create(&path, container, vec![spec], RecorderOptions::default()).unwrap();
    for p in packets {
        match alphas.iter().find(|(t, _)| *t == p.pts_ns) {
            Some((_, a)) => rec.write_with_alpha(0, p.packet(), a).unwrap(),
            None => rec.write(0, p.packet()).unwrap(),
        }
    }
    rec.finish().unwrap();
    read(&path, source)
}

pub fn read(path: &Path, source: Vec<Picture>) -> Clip {
    let mut d = lightair_media::demux::open(path).unwrap();
    let track = d.tracks()[0].clone();
    d.select(&[0]);
    let packets = crate::support::read_all(&mut *d);
    Clip { source, track, packets }
}

/// Every picture a software decoder gives for the packets, in the order they come out, after
/// the end of the stream is signalled.
pub fn decode(track: &Track, packets: &[Packet], options: VideoOptions) -> Vec<VideoFrame> {
    let mut d = soft::video_decoder(track, options).expect("a software decoder");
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

pub fn cpu(f: &VideoFrame) -> &CpuImage {
    match &f.image.pixels {
        Pixels::Cpu(i) => i,
        #[allow(unreachable_patterns)]
        _ => panic!("a picture in memory"),
    }
}

/// The samples of plane `p` of a CPU picture (8-bit: bytes; deeper: little-endian pairs), one
/// per column and row, the stride's padding left out.
pub fn samples(img: &CpuImage, p: usize, depth: u8) -> Vec<u16> {
    let plane = &img.planes[p];
    let (w, h) = match p {
        0 | 3 => (img.width as usize, img.height as usize),
        _ => {
            use lightair_media::decode::PixelFormat::*;
            let (sx, sy) = match img.format {
                Yuv { chroma_shift, .. } | YuvaPlanar { chroma_shift, .. } => chroma_shift,
                _ => (0, 0),
            };
            ((img.width as usize).div_ceil(1 << sx), (img.height as usize).div_ceil(1 << sy))
        }
    };
    let mut out = Vec::with_capacity(w * h);
    for r in 0..h {
        let row = &plane.data[r * plane.stride..];
        for c in 0..w {
            out.push(if depth > 8 { u16::from_le_bytes([row[c * 2], row[c * 2 + 1]]) } else { row[c] as u16 });
        }
    }
    out
}

/// The number a decoded picture's blocks along the top say it is (8-bit luma or 8-bit-scaled).
pub fn which(img: &CpuImage, depth: u8) -> usize {
    let y = samples(img, 0, depth);
    let w = img.width as usize;
    (0..8).map(|b| usize::from(y[8 * w + 8 * b + 4] >> (depth - 8) > 120) << b).sum()
}

/// The mean absolute difference between two sample lists.
pub fn mean_diff(a: &[u16], b: &[u16]) -> f64 {
    assert_eq!(a.len(), b.len());
    a.iter().zip(b).map(|(&x, &y)| (x as f64 - y as f64).abs()).sum::<f64>() / a.len() as f64
}

/// The picture with `amount` steps of pseudo-random noise on its luma (none when 0).
fn noisy(mut p: Picture, amount: u16) -> Picture {
    if amount == 0 {
        return p;
    }
    let mut seed = 0x2545_F491_4F6C_DD1Du64 ^ p.y[0] as u64;
    for v in p.y.iter_mut() {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        let n = (seed >> 33) as u16 % (2 * amount + 1);
        *v = (*v + n).saturating_sub(amount).min(255);
    }
    p
}
