//! The tests' media, how an export is made, and how what it made is read back.

#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use lightair_encode::encoder::{EncodedVideo, VideoOutput, VideoSettings};
use lightair_encode::software::vp9;
use lightair_encode::{Container, Recorder, RecorderOptions, TrackFormat, TrackSpec, VideoCodec};
use lightair_media::decode::{PixelFormat, Pixels, Plane, VideoFrame, VideoOptions, audio_decoder, video_decoder};
use lightair_media::{Demuxer, Packet, Timebase, Track, TrackKind};
use lightair_render::exporter::ExportSettings;
use lightair_render::native::NativeBackend;
use lightair_render::seqrender::SequenceRenderer;
use lightair_render::sequence::Project;

#[path = "../media/support.rs"]
mod clips;
#[allow(unused_imports)] // the render tests use it everywhere; the export tests only on macOS
pub use clips::turned;

/// Media read by Lightair's own reader alone, and one sound cache for the run (see
/// `tests/render/main.rs`).
pub fn setup() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        lightair_render::media::set_backend(Arc::new(NativeBackend));
        let cache = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("export-sound-cache");
        let _ = std::fs::remove_dir_all(&cache);
        std::fs::create_dir_all(&cache).unwrap();
        lightair_render::sound::set_cache(cache);
    });
}

/// A renderer for the project's first canvas, or `None` (said) without a GPU.
pub fn renderer(p: &Project) -> Option<SequenceRenderer> {
    SequenceRenderer::new(p.first()).map_err(|e| eprintln!("no renderer here ({e}); skipping")).ok()
}

/// A numbered VP9 clip (64×48, 30 fps, a key frame every 10; see `tests/media/support.rs`).
pub fn numbered_clip(dir: &Path, frames: usize) -> Option<PathBuf> {
    clips::clip(dir, "numbered.mp4", frames, 10, (30, 1))
}

/// Exports `range` with Lightair's own encoders: where it went.
pub fn export(r: &mut SequenceRenderer, dir: &Path, name: &str, s: &ExportSettings, range: (u64, u64)) -> PathBuf {
    lightair_render::sound::prepare(r.seq()).unwrap();
    let out = dir.join(name);
    lightair_render::export_sink::export(r, &out, s, range, &mut |_| true)
        .unwrap_or_else(|f| panic!("{name}: {} (started: {})", f.error, f.started));
    let target = s.migrated().target(&out);
    if s.container == lightair_render::exporter::Container::Png {
        target.parent().unwrap().to_path_buf()
    } else {
        target
    }
}

/// `pictures` (8-bit planar 4:2:0 luma, flat chroma, `w`×`h`) through VP9 into an MP4 at 30 fps,
/// a key frame every `gop`; `None` (said) without libvpx.
pub fn vp9_mp4(path: &Path, w: u32, h: u32, gop: u32, pictures: &[Vec<u8>]) -> Option<PathBuf> {
    let got: Arc<Mutex<Vec<EncodedVideo>>> = Arc::default();
    let sink = got.clone();
    let mut settings = VideoSettings::streaming(VideoCodec::Vp9, w, h, 30, 8000);
    settings.keyframe_interval_s = gop as f32 / 30.0;
    let options = vp9::Options { cpu_used: 5, threads: 0, tile_columns: 0, lag_in_frames: 0, pass: Default::default() };
    let sink = Box::new(move |o| {
        if let VideoOutput::Packet(p) = o {
            sink.lock().unwrap().push(p);
        }
    });
    let Ok(enc) = vp9::Encoder::new(settings, options, sink, None) else {
        eprintln!("no VP9 encoder in this build; skipping");
        return None;
    };
    let c = vec![128u8; (w.div_ceil(2) * h.div_ceil(2)) as usize];
    let cs = w.div_ceil(2) as usize;
    for (i, y) in pictures.iter().enumerate() {
        let frame = vp9::Frame::I420 { y, u: &c, v: &c, y_stride: w as usize, uv_stride: cs };
        enc.encode(frame, i as i64 * 1_000_000_000 / 30, false).unwrap();
    }
    enc.finish().unwrap();
    let packets = got.lock().unwrap().clone();
    let format = packets[0].format.clone().unwrap();
    let mut rec = Recorder::create(
        path,
        Container::Mp4,
        vec![TrackSpec::new(TrackFormat::Video((*format).clone()))],
        RecorderOptions::default(),
    )
    .unwrap();
    for p in &packets {
        rec.write(0, p.packet()).unwrap();
    }
    rec.finish().unwrap();
    Some(path.to_path_buf())
}

pub fn open(path: &Path) -> Box<dyn Demuxer> {
    lightair_media::demux::open(path).unwrap_or_else(|e| panic!("{} doesn't open: {e}", path.display()))
}

pub fn read_all(d: &mut dyn Demuxer) -> Vec<Packet> {
    let mut out = Vec::new();
    while let Some(p) = d.read().expect("the file reads to its end") {
        out.push(p);
    }
    out
}

pub fn track(d: &dyn Demuxer, kind: TrackKind) -> Option<Track> {
    d.tracks().iter().find(|t| t.kind == kind).cloned()
}

/// A decoded picture: luma at its depth, and alpha from 0 to 1 when it has one.
pub struct Pic {
    pub w: usize,
    pub h: usize,
    pub depth: u8,
    pub y: Vec<u16>,
    pub alpha: Option<Vec<f32>>,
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

fn half(bits: u16) -> f32 {
    let (s, e, m) = ((bits >> 15) as u32, ((bits >> 10) & 31) as i32, (bits & 0x3FF) as f32);
    let v = if e == 0 { m / 1024.0 * 2f32.powi(-14) } else { (1.0 + m / 1024.0) * 2f32.powi(e - 15) };
    if s == 1 { -v } else { v }
}

fn pic(f: &VideoFrame) -> Pic {
    let Pixels::Cpu(img) = &f.image.pixels else { panic!("a picture in memory") };
    let (w, h) = (img.width as usize, img.height as usize);
    let p = &img.planes;
    let with = |depth: u8, y: Vec<u16>, alpha: Option<Vec<f32>>| Pic { w, h, depth, y, alpha };
    match img.format {
        PixelFormat::Yuv { depth, .. } => with(depth, samples(&p[0], w, h, depth > 8, 0), None),
        PixelFormat::YuvaPlanar { depth, .. } | PixelFormat::Yuva444 { depth } => {
            let max = ((1u32 << depth) - 1) as f32;
            let a = samples(&p[3], w, h, depth > 8, 0).iter().map(|&v| v as f32 / max).collect();
            with(depth, samples(&p[0], w, h, depth > 8, 0), Some(a))
        }
        PixelFormat::Nv12 => with(8, samples(&p[0], w, h, false, 0), None),
        PixelFormat::P010 | PixelFormat::P210 => with(10, samples(&p[0], w, h, true, 6), None),
        PixelFormat::Bgra8 | PixelFormat::Rgba8 => {
            let px: Vec<&[u8]> = (0..h)
                .flat_map(|r| (0..w).map(move |c| (r, c)))
                .map(|(r, c)| &p[0].data[r * p[0].stride + c * 4..][..4])
                .collect();
            // luma enough to tell light from dark: the green channel
            with(8, px.iter().map(|q| q[1] as u16).collect(), Some(px.iter().map(|q| q[3] as f32 / 255.0).collect()))
        }
        PixelFormat::Rgba16F => {
            let at = |r: usize, c: usize, k: usize| {
                let i = r * p[0].stride + c * 8 + k * 2;
                half(u16::from_le_bytes([p[0].data[i], p[0].data[i + 1]]))
            };
            let all: Vec<(usize, usize)> = (0..h).flat_map(|r| (0..w).map(move |c| (r, c))).collect();
            with(
                8,
                all.iter().map(|&(r, c)| (at(r, c, 1).clamp(0.0, 1.0) * 255.0) as u16).collect(),
                Some(all.iter().map(|&(r, c)| at(r, c, 3)).collect()),
            )
        }
    }
}

/// Every picture of a file's video, decoded on the CPU at its own depth, in presentation order.
pub fn pictures(path: &Path) -> Vec<Pic> {
    let mut d = open(path);
    let t = track(&*d, TrackKind::Video).expect("a picture track");
    d.select(&[t.index]);
    let mut dec = video_decoder(&t, VideoOptions { gpu: false, keep_depth: true })
        .unwrap_or_else(|e| panic!("no decoder for {:?}: {e}", t.codec));
    let mut out = Vec::new();
    for p in read_all(&mut *d) {
        dec.send(&p).unwrap();
        while let Some(f) = dec.receive().unwrap() {
            out.push(pic(&f));
        }
    }
    dec.flush().unwrap();
    while let Some(f) = dec.receive().unwrap() {
        out.push(pic(&f));
    }
    out
}

/// Which numbered frame a picture shows (blocks of `tests/media/support.rs`, at any scale).
pub fn number(p: &Pic) -> usize {
    let k = p.w / 64;
    let light = 120u16 << (p.depth - 8);
    (0..8).map(|b| usize::from(p.y[8 * k * p.w + (8 * b + 4) * k] > light) << b).sum()
}

/// A file's first sound track decoded, its priming dropped and cut at its length.
pub fn sound(path: &Path) -> (Track, Vec<f32>) {
    let mut d = open(path);
    let t = track(&*d, TrackKind::Audio).expect("a sound track");
    d.select(&[t.index]);
    let mut dec = audio_decoder(&t).unwrap();
    let rate = t.audio.as_ref().unwrap().rate;
    let ch = t.audio.as_ref().unwrap().channels as usize;
    let end = t.duration.map(|d| t.timebase.rescale(d, Timebase::per_second(rate)));
    let mut out = Vec::new();
    let mut take = |f: lightair_media::decode::AudioFrame| {
        for (j, s) in f.samples.chunks_exact(ch).enumerate() {
            let at = f.pts + j as i64;
            if at >= 0 && end.is_none_or(|e| at < e) {
                out.extend_from_slice(s);
            }
        }
    };
    for p in read_all(&mut *d) {
        dec.send(&p).unwrap();
        while let Some(f) = dec.receive().unwrap() {
            take(f);
        }
    }
    dec.flush().unwrap();
    while let Some(f) = dec.receive().unwrap() {
        take(f);
    }
    (t, out)
}

/// A sound file's length in frames at `rate`.
pub fn frames_long(t: &Track, rate: u32) -> i64 {
    t.timebase.rescale(t.duration.expect("a known length"), Timebase::per_second(rate))
}
