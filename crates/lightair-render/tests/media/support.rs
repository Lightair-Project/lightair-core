//! Media made for the tests.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use lightair_encode::encoder::{EncodedVideo, VideoOutput, VideoSettings};
use lightair_encode::software::vp9;
use lightair_encode::{Container, Recorder, RecorderOptions, TrackFormat, TrackSpec, VideoCodec};

pub const W: u32 = 64;
pub const H: u32 = 48;

/// Whether this machine has a GPU to draw with (a note when it hasn't).
pub fn gpu() -> bool {
    match lightair_render::shared_gpu() {
        Ok(_) => true,
        Err(e) => {
            eprintln!("no GPU here ({e}); skipping");
            false
        }
    }
}

/// Frame `i`'s luma plane: its number in binary as eight dark or light blocks along the top
/// (rows 0..16), grey below.
fn numbered(i: usize) -> Vec<u8> {
    let (w, h) = (W as usize, H as usize);
    let mut y = vec![110u8; w * h];
    for row in 0..16 {
        for x in 0..64 {
            y[row * w + x] = if i >> (x / 8) & 1 == 1 { 200 } else { 40 };
        }
    }
    y
}

/// Which frame an RGBA picture of `w` pixels across is, read off the blocks along the top.
pub fn which(rgba: &[u8], w: usize) -> usize {
    // the blocks are 8 pixels wide at the clip's own width
    let k = w / W as usize;
    (0..8).map(|b| usize::from(rgba[(8 * k * w + (8 * b + 4) * k) * 4] > 120) << b).sum()
}

/// `frames` frames of a VP9 clip, 64×48 at `fps` (a fraction), a key frame every `gop`, in an
/// MP4 called `name`.
pub fn clip(dir: &Path, name: &str, frames: usize, gop: u32, fps: (u32, u32)) -> Option<PathBuf> {
    let got: Arc<Mutex<Vec<EncodedVideo>>> = Arc::default();
    let sink = got.clone();
    let mut settings = VideoSettings::streaming(VideoCodec::Vp9, W, H, 30, 3000);
    (settings.fps_num, settings.fps_den) = fps;
    settings.keyframe_interval_s = gop as f32 * fps.1 as f32 / fps.0 as f32;
    let options = vp9::Options { cpu_used: 5, threads: 1, tile_columns: 0, lag_in_frames: 0, pass: Default::default() };
    let sink = Box::new(move |o| {
        if let VideoOutput::Packet(p) = o {
            sink.lock().unwrap().push(p);
        }
    });
    let Ok(enc) = vp9::Encoder::new(settings, options, sink, None) else {
        eprintln!("no VP9 encoder in this build; skipping");
        return None;
    };
    let c = vec![128u8; (W * H / 4) as usize];
    for i in 0..frames {
        let y = numbered(i);
        let frame = vp9::Frame::I420 { y: &y, u: &c, v: &c, y_stride: W as usize, uv_stride: (W / 2) as usize };
        enc.encode(frame, i as i64 * 1_000_000_000 * fps.1 as i64 / fps.0 as i64, false).unwrap();
    }
    enc.finish().unwrap();
    let packets = got.lock().unwrap().clone();
    let format = packets[0].format.clone().expect("the first picture carries the format");
    let path = dir.join(name);
    let spec = TrackSpec::new(TrackFormat::Video((*format).clone()));
    let mut rec = Recorder::create(&path, Container::Mp4, vec![spec], RecorderOptions::default()).unwrap();
    for p in &packets {
        rec.write(0, p.packet()).unwrap();
    }
    rec.finish().unwrap();
    Some(path)
}

/// A copy of the MP4 at `path` whose first track is turned by `degrees` clockwise (a phone's
/// portrait video: the picture is stored on its side and a matrix in the track header says how
/// to show it): its `tkhd` matrix rewritten.
pub fn turned(path: &Path, degrees: u32, name: &str) -> PathBuf {
    let mut bytes = std::fs::read(path).unwrap();
    let one = 0x0001_0000i32;
    let (a, b, c, d) = match degrees {
        90 => (0, one, -one, 0),
        180 => (-one, 0, 0, -one),
        270 => (0, -one, one, 0),
        _ => (one, 0, 0, one),
    };
    // every track header in the file (a finished recording keeps its fragments' as free space)
    let heads: Vec<usize> = (0..bytes.len() - 4).filter(|&i| &bytes[i..i + 4] == b"tkhd").collect();
    assert!(!heads.is_empty(), "a track header");
    for at in heads {
        // after the type: version and flags, then (version 0) times, id, reserved, duration, 8
        // reserved, layer, alternate group, volume, 2 reserved, and the matrix
        let times = if bytes[at + 4] == 1 { 8 + 8 + 4 + 4 + 8 } else { 4 + 4 + 4 + 4 + 4 };
        let matrix = at + 4 + 4 + times + 8 + 2 + 2 + 2 + 2;
        for (k, v) in [a, b, 0, c, d, 0, 0, 0, 0x4000_0000].into_iter().enumerate() {
            bytes[matrix + k * 4..matrix + k * 4 + 4].copy_from_slice(&v.to_be_bytes());
        }
    }
    let out = path.with_file_name(name);
    std::fs::write(&out, bytes).unwrap();
    out
}
