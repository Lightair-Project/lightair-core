//! Media made for the render tests by Lightair's own encoders and writers: pictures through VP9
//! into MP4 (or Matroska, with PCM sound tracks beside them), tones as WAVs, stills as PNGs.

#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use lightair_encode::encoder::{EncodedVideo, VideoOutput, VideoSettings};
use lightair_encode::software::vp9;
use lightair_encode::{
    AudioFormat, Container, Packet, Pcm, Recorder, RecorderOptions, TrackFormat, TrackSpec, VideoCodec,
};

/// The rate every made sound is at.
pub const RATE: u32 = 48_000;

pub const RED: [u8; 3] = [255, 0, 0];
pub const BLUE: [u8; 3] = [0, 0, 255];

/// A colour as `0xRRGGBB`.
pub const fn rgb(c: u32) -> [u8; 3] {
    [(c >> 16) as u8, (c >> 8) as u8, c as u8]
}

/// A mono sound track of a made file: its name (`None`: unnamed) and its samples at [`RATE`].
pub struct Sound<'a> {
    pub name: Option<&'a str>,
    pub mono: Vec<f32>,
}

/// A sine of `hz` at `amp` (a fraction of full scale) for `secs`, mono at [`RATE`], its level
/// times `gain(t)` (`t` in seconds).
pub fn sine(hz: f32, amp: f32, secs: f32, gain: impl Fn(f32) -> f32) -> Vec<f32> {
    let n = (secs * RATE as f32).round() as usize;
    (0..n)
        .map(|i| {
            let t = i as f32 / RATE as f32;
            amp * gain(t) * (t * hz * std::f32::consts::TAU).sin()
        })
        .collect()
}

/// Mono samples on both channels, interleaved.
pub fn both(mono: &[f32]) -> Vec<f32> {
    mono.iter().flat_map(|v| [*v; 2]).collect()
}

/// A WAV of `mono` on both channels at [`RATE`].
pub fn wav(dir: &Path, name: &str, mono: &[f32]) -> PathBuf {
    let path = dir.join(name);
    lightair_render::sound::write_wav(&path, &both(mono), RATE).unwrap();
    path
}

/// A WAV of a sine of `hz` at an eighth of full scale (a test tone's usual level), `secs` long.
pub fn tone(dir: &Path, name: &str, hz: f32, secs: f32) -> PathBuf {
    wav(dir, name, &sine(hz, 0.125, secs, |_| 1.0))
}

/// A PNG of `w`×`h` in one colour, opaque.
pub fn png(path: &Path, w: u32, h: u32, colour: [u8; 3]) {
    let rgba: Vec<u8> = (0..w * h).flat_map(|_| [colour[0], colour[1], colour[2], 255]).collect();
    lightair_encode::stills::png::write_rgba8(path, w, h, &rgba, false, lightair_encode::stills::png::Effort::Fast)
        .unwrap();
}

/// A video of `w`×`h` (even) at `fps`, `frames` long, frame `i`'s pixel at `(x, y)` coloured
/// `draw(i, x, y)` (drawn in 2×2 blocks), through VP9 (BT.709, limited range): in an MP4, or in a
/// Matroska file with `sounds` as mono 16-bit PCM tracks when there are any. `None` (said) without libvpx.
pub fn video(
    path: &Path,
    (w, h): (u32, u32),
    fps: u32,
    frames: usize,
    draw: impl Fn(usize, u32, u32) -> [u8; 3],
    sounds: &[Sound],
) -> Option<PathBuf> {
    let got: Arc<Mutex<Vec<EncodedVideo>>> = Arc::default();
    let sink = got.clone();
    let mut settings = VideoSettings::streaming(VideoCodec::Vp9, w, h, fps, 4_000);
    settings.keyframe_interval_s = 1.0;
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
    let (w, h) = (w as usize, h as usize);
    let mut bgra = vec![255u8; w * h * 4];
    for i in 0..frames {
        for by in (0..h).step_by(2) {
            for bx in (0..w).step_by(2) {
                let [r, g, b] = draw(i, bx as u32, by as u32);
                for (x, y) in [(bx, by), (bx + 1, by), (bx, by + 1), (bx + 1, by + 1)] {
                    let at = (y * w + x) * 4;
                    bgra[at..at + 3].copy_from_slice(&[b, g, r]);
                }
            }
        }
        enc.encode(vp9::Frame::Bgra { data: &bgra, stride: w * 4 }, i as i64 * 1_000_000_000 / fps as i64, false)
            .unwrap();
    }
    enc.finish().unwrap();
    let packets = got.lock().unwrap().clone();
    let format = packets[0].format.clone().expect("the first picture carries the format");
    let mut specs = vec![TrackSpec::new(TrackFormat::Video((*format).clone()))];
    for s in sounds {
        let spec = TrackSpec::new(TrackFormat::Audio(AudioFormat::pcm(Pcm::S16, RATE, 1)));
        specs.push(match s.name {
            Some(name) => spec.named(name),
            None => spec,
        });
    }
    let container = if sounds.is_empty() { Container::Mp4 } else { Container::Mkv };
    let mut rec = Recorder::create(path, container, specs, RecorderOptions::default()).unwrap();
    for p in &packets {
        rec.write(0, p.packet()).unwrap();
    }
    // the sound a tenth of a second at a time
    for (k, s) in sounds.iter().enumerate() {
        let step = RATE as usize / 10;
        for (n, piece) in s.mono.chunks(step).enumerate() {
            let bytes: Vec<u8> =
                piece.iter().flat_map(|v| ((v.clamp(-1.0, 1.0) * 32_767.0).round() as i16).to_le_bytes()).collect();
            rec.write(k + 1, Packet::audio(&bytes, n as i64 * 100_000_000)).unwrap();
        }
    }
    rec.finish().unwrap();
    Some(path.to_path_buf())
}

/// A video of one colour, `secs` long at 30 fps.
pub fn solid(dir: &Path, name: &str, size: (u32, u32), colour: [u8; 3], secs: u32) -> Option<PathBuf> {
    video(&dir.join(name), size, 30, secs as usize * 30, |_, _, _| colour, &[])
}

/// A video whose left half is `left` and right half `right`, `secs` long at 30 fps.
pub fn halves(dir: &Path, name: &str, size: (u32, u32), left: [u8; 3], right: [u8; 3], secs: u32) -> Option<PathBuf> {
    video(&dir.join(name), size, 30, secs as usize * 30, |_, x, _| if x < size.0 / 2 { left } else { right }, &[])
}

/// A test card that moves: eight colour bars across the top two thirds, a grey ramp along the
/// bottom third, a white square crossing the bars four pixels a frame, and the frame's number
/// in binary as eight dark or light blocks along the bottom edge (every frame different).
pub fn card(i: usize, x: u32, y: u32, (w, h): (u32, u32)) -> [u8; 3] {
    const BARS: [[u8; 3]; 8] = [
        [235, 235, 235],
        [235, 235, 16],
        [16, 235, 235],
        [16, 235, 16],
        [235, 16, 235],
        [235, 16, 16],
        [16, 16, 235],
        [16, 16, 16],
    ];
    let side = h / 6;
    let sx = (4 * i as u32) % w;
    if (sx..sx + side).contains(&x) && (h / 4..h / 4 + side).contains(&y) {
        return [255, 255, 255];
    }
    if y >= h - h / 12 {
        return if (i >> (x * 8 / w)) & 1 == 1 { [220, 220, 220] } else { [30, 30, 30] };
    }
    if y < h * 2 / 3 {
        return BARS[(x * 8 / w) as usize];
    }
    let v = (x * 255 / w) as u8;
    [v, v, v]
}

/// [`card`] as a video, `secs` long at `fps`.
pub fn moving_card(dir: &Path, name: &str, size: (u32, u32), fps: u32, secs: u32) -> Option<PathBuf> {
    video(&dir.join(name), size, fps, (secs * fps) as usize, |i, x, y| card(i, x, y, size), &[])
}
