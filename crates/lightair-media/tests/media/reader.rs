//! The reader over real decoders: the frame a time asks for, in any order and from any cursor;
//! frames at the file's own rate and at another; a clock's frame; sound ranges against a whole
//! decode, resampled lengths and the seams of long tracks. Pictures are clips made here: each
//! frame carries its own number as dark and light blocks, so a decoded frame says which one it is. Software VP9 makes
//! them everywhere; on macOS VideoToolbox's H.264 too (B-frames, an edit list), and AudioToolbox's
//! AAC and Apple Lossless for sound.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use lightair_encode::encoder::{EncodedVideo, VideoOutput, VideoSettings};
use lightair_encode::software::vp9;
use lightair_encode::{Container, Recorder, RecorderOptions, TrackFormat, TrackSpec, VideoCodec};
use lightair_media::Rational;
use lightair_media::decode::{Pixels, VideoFrame, VideoOptions};
use lightair_media::reader::{self, Media, Paced, RealTime};

use crate::support::audio::wav;

const W: u32 = 64;
const H: u32 = 48;

/// Frame `i`'s luma plane, `w` by `h`: its number in binary as eight dark or light blocks along
/// the top, grey below. Lossy coding blurs the blocks' edges, never a block's middle.
fn numbered(i: usize, w: usize, h: usize) -> Vec<u8> {
    let mut y = vec![110u8; w * h];
    for row in 0..16 {
        for x in 0..64 {
            y[row * w + x] = if i >> (x / 8) & 1 == 1 { 200 } else { 40 };
        }
    }
    y
}

/// A clip: its file, how many frames it has and at what rate.
struct Clip {
    path: PathBuf,
    frames: usize,
}

/// A VP9 clip in MP4 of `frames` flat frames at `fps` (a fraction), a key frame every `gop`.
fn vp9_clip(dir: &Path, name: &str, frames: usize, gop: u32, fps: (u32, u32)) -> Option<Clip> {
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
    for i in 0..frames {
        let y = numbered(i, W as usize, H as usize);
        let c = vec![128u8; (W * H / 4) as usize];
        let frame = vp9::Frame::I420 { y: &y, u: &c, v: &c, y_stride: W as usize, uv_stride: (W / 2) as usize };
        enc.encode(frame, i as i64 * 1_000_000_000 * fps.1 as i64 / fps.0 as i64, false).unwrap();
    }
    enc.finish().unwrap();
    let packets = got.lock().unwrap().clone();
    assert_eq!(packets.len(), frames, "a packet for each frame");
    let path = write_mp4(dir, name, &packets);
    Some(Clip { path, frames })
}

fn write_mp4(dir: &Path, name: &str, packets: &[EncodedVideo]) -> PathBuf {
    let format = packets[0].format.clone().expect("the first picture carries the format");
    let spec = TrackSpec::new(TrackFormat::Video((*format).clone()));
    let path = dir.join(name);
    let mut rec = Recorder::create(&path, Container::Mp4, vec![spec], RecorderOptions::default()).unwrap();
    for p in packets {
        rec.write(0, p.packet()).unwrap();
    }
    rec.finish().unwrap();
    path
}

fn cpu() -> VideoOptions {
    VideoOptions { gpu: false, keep_depth: false }
}

/// Which frame a decoded picture is: its number, read off the blocks along the top.
fn which(f: &VideoFrame) -> usize {
    let Pixels::Cpu(img) = &f.image.pixels else { panic!("a picture in memory") };
    let (data, stride) = (&img.planes[0].data, img.planes[0].stride);
    (0..8).map(|b| usize::from(data[8 * stride + 8 * b + 4] > 120) << b).sum()
}

/// A copy of the clip's file under a new name: opened as another file, so what is read of it
/// is decoded and not found in what another test read.
fn fresh(clip: &Clip, tag: &str) -> Arc<Media> {
    let copy = clip.path.with_file_name(format!("{tag}-{}", clip.path.file_name().unwrap().to_str().unwrap()));
    std::fs::copy(&clip.path, &copy).unwrap();
    reader::open(&copy).unwrap()
}

/// Every frame's time in the track's timebase, read in order.
fn times(clip: &Clip) -> Vec<i64> {
    let m = reader::open(&clip.path).unwrap();
    let mut v = m.video(cpu()).unwrap();
    let mut out = Vec::new();
    while let Some(f) = v.next_frame().unwrap() {
        out.push(f.pts);
    }
    assert_eq!(out.len(), clip.frames, "every frame comes once");
    out
}

/// Each time asked for (a frame's own, and the last tick before the next frame), in `order`,
/// from one cursor: the frame shown then.
fn assert_frames_at(clip: &Clip, m: &Arc<Media>, order: &[usize], what: &str) {
    let t = times(clip);
    let mut v = m.video(cpu()).unwrap();
    for &i in order {
        let own = v.frame_at(t[i]).unwrap().expect("a frame");
        assert_eq!((which(&own), own.pts), (i, t[i]), "{what}: the frame's own time, frame {i}");
        if i + 1 < clip.frames {
            let late = v.frame_at(t[i + 1] - 1).unwrap().expect("a frame");
            assert_eq!(which(&late), i, "{what}: just before frame {} is still frame {i}", i + 1);
        }
    }
}

/// A fixed shuffle of `0..n`.
fn shuffled(n: usize) -> Vec<usize> {
    let mut v: Vec<usize> = (0..n).collect();
    let mut seed = 0x2545_F491_4F6C_DD1Du64;
    for i in (1..n).rev() {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        v.swap(i, (seed % (i as u64 + 1)) as usize);
    }
    v
}

#[test]
fn every_frame_of_a_clip_is_the_frame_asked_for_forwards_backwards_and_at_random() {
    let dir = tempfile::tempdir().unwrap();
    // four GOPs of ten
    let Some(clip) = vp9_clip(dir.path(), "gops.mp4", 40, 10, (30, 1)) else { return };
    let n = clip.frames;
    assert_frames_at(&clip, &fresh(&clip, "fwd"), &(0..n).collect::<Vec<_>>(), "forwards");
    assert_frames_at(&clip, &fresh(&clip, "back"), &(0..n).rev().collect::<Vec<_>>(), "backwards");
    assert_frames_at(&clip, &fresh(&clip, "shuffled"), &shuffled(n), "shuffled");
    // jumping between the first and the last GOP, then a step back into the middle of one
    let zigzag: Vec<usize> = [0, 39, 1, 38, 12, 11, 25, 10, 9, 30, 29, 31].to_vec();
    assert_frames_at(&clip, &fresh(&clip, "zigzag"), &zigzag, "zigzag");
}

#[test]
fn a_time_before_the_first_frame_shows_the_first_and_one_after_the_last_shows_the_last() {
    let dir = tempfile::tempdir().unwrap();
    let Some(clip) = vp9_clip(dir.path(), "edges.mp4", 20, 10, (30, 1)) else { return };
    let m = fresh(&clip, "edges");
    let mut v = m.video(cpu()).unwrap();
    let last = times(&clip)[19];
    assert_eq!(which(&v.frame_at(last + 100_000).unwrap().unwrap()), 19);
    assert_eq!(which(&v.frame_at(-5_000).unwrap().unwrap()), 0);
}

#[test]
fn a_new_cursor_asking_for_the_start_gets_frame_zero_after_another_read_a_later_frame() {
    let dir = tempfile::tempdir().unwrap();
    let Some(clip) = vp9_clip(dir.path(), "cursors.mp4", 40, 10, (30, 1)) else { return };
    let m = fresh(&clip, "cursors");
    let t = times(&clip);
    // one cursor lands exactly on a later key frame (a run that starts there)
    let mut first = m.video(cpu()).unwrap();
    assert_eq!(which(&first.frame_at(t[30]).unwrap().unwrap()), 30);
    // another one, on the same file, is asked for the start, by time zero and by a time before it
    let mut second = m.video(cpu()).unwrap();
    assert_eq!(which(&second.frame_at(t[0]).unwrap().unwrap()), 0, "time zero");
    let mut third = m.video(cpu()).unwrap();
    assert_eq!(which(&third.frame_at(i64::MIN / 4).unwrap().unwrap()), 0, "before the start");
    let mut fourth = m.video(cpu()).unwrap();
    assert_eq!(which(&fourth.next_frame().unwrap().unwrap()), 0, "the first frame in order");
}

/// What `Paced` gives for `clip` at `rate`, as frame numbers.
fn paced(clip: &Clip, tag: &str, rate: Rational) -> Vec<usize> {
    let v = fresh(clip, tag).video(cpu()).unwrap();
    let mut p = Paced::new(v, 0, rate);
    let mut out = Vec::new();
    while let Some(f) = p.next_frame().unwrap() {
        out.push(which(&f));
        assert!(out.len() <= clip.frames * 4, "it ends");
    }
    out
}

#[test]
fn frames_paced_at_the_files_own_rate_come_once_each_at_30_and_at_29_97() {
    let dir = tempfile::tempdir().unwrap();
    for (name, fps) in [("p30.mp4", (30, 1)), ("p2997.mp4", (30_000, 1001)), ("p25.mp4", (25, 1))] {
        let Some(clip) = vp9_clip(dir.path(), name, 60, 20, fps) else { return };
        let rate = reader::rate_of(fps.0 as f64 / fps.1 as f64);
        assert_eq!(paced(&clip, name, rate), (0..60).collect::<Vec<_>>(), "{name}: not a frame twice, none left out");
    }
}

#[test]
fn frames_paced_at_twice_the_rate_are_each_held_for_two() {
    let dir = tempfile::tempdir().unwrap();
    let Some(clip) = vp9_clip(dir.path(), "double.mp4", 30, 10, (30, 1)) else { return };
    assert_eq!(paced(&clip, "double", Rational::new(60, 1)), (0..30).flat_map(|i| [i, i]).collect::<Vec<_>>());
}

// the reader keeps the last frame for a whole output step (a frame of the slower rate) where an
// fps filter ends with the file
#[test]
fn frames_paced_at_a_slower_rate_are_skipped_like_an_fps_filter_and_end_with_the_file() {
    let dir = tempfile::tempdir().unwrap();
    let Some(clip) = vp9_clip(dir.path(), "slower.mp4", 30, 10, (30, 1)) else { return };
    let at = |fps| paced(&clip, &format!("s{fps}"), Rational::new(fps, 1));
    // the file's last frame at or before n/rate
    assert_eq!(at(24), (0..24).map(|n| n * 30 / 24).collect::<Vec<_>>(), "24 fps");
    assert_eq!(at(15), (0..15).map(|n| n * 2).collect::<Vec<_>>(), "15 fps");
}

#[test]
fn a_paced_cursor_started_again_from_a_time_gives_frames_from_there() {
    let dir = tempfile::tempdir().unwrap();
    let Some(clip) = vp9_clip(dir.path(), "restart.mp4", 30, 10, (30, 1)) else { return };
    let v = fresh(&clip, "restart").video(cpu()).unwrap();
    let mut p = Paced::new(v, 0, Rational::new(30, 1));
    for _ in 0..5 {
        p.next_frame().unwrap().unwrap();
    }
    // a second in, then the frame at 500 ms (frame 15), in order from there
    p.restart(500_000_000);
    let got: Vec<usize> = (0..3).map(|_| which(&p.next_frame().unwrap().unwrap())).collect();
    assert_eq!(got, [15, 16, 17]);
    p.restart(0);
    assert_eq!(which(&p.next_frame().unwrap().unwrap()), 0);
}

#[test]
fn a_real_time_source_shows_the_frame_its_clock_is_at_looping_restarting_and_at_speed() {
    let dir = tempfile::tempdir().unwrap();
    let Some(clip) = vp9_clip(dir.path(), "clock.mp4", 30, 10, (30, 1)) else { return };
    let new = |tag: &str, start: i64, speed: f64, looping: bool| {
        RealTime::new(fresh(&clip, tag).video(cpu()).unwrap(), start, speed, looping)
    };
    let ms = |t: i64| t * 1_000_000;
    let start = 10_000_000_000;
    let mut rt = new("plain", start, 1.0, false);
    // the clock's time into the clip: frame = ms * 30 / 1000 (+1 ms so a frame's own time is inside it)
    for into in [0i64, 100, 500, 733, 966] {
        let f = rt.frame(start + ms(into) + 1_000).unwrap().unwrap();
        assert_eq!(which(&f), (into * 30 / 1000) as usize, "{into} ms in");
    }
    assert_eq!(which(&rt.frame(start - ms(500)).unwrap().unwrap()), 0, "before it starts: its first frame");
    assert!(rt.frame(start + ms(1_500)).unwrap().is_none(), "played to the end");
    assert!(rt.ended(start + ms(1_500)));

    // looping: a second and a half in is half a second in
    let mut looping = new("loop", start, 1.0, true);
    assert_eq!(which(&looping.frame(start + ms(1_500) + 1_000).unwrap().unwrap()), 15);
    assert!(!looping.ended(start + ms(60_000)));

    // restarted at a later clock time: its start again
    rt.restart(start + ms(5_000));
    assert_eq!(which(&rt.frame(start + ms(5_000) + 1_000).unwrap().unwrap()), 0);

    // twice the speed from 200 ms in: 100 ms of clock is 200 ms of the clip
    let mut fast = new("fast", start, 1.0, false);
    let at = start + ms(200);
    fast.set_speed(2.0, at);
    let f = fast.frame(at + ms(100) + 1_000).unwrap().unwrap();
    assert_eq!(which(&f), 12, "400 ms into the clip");
}

#[cfg(target_os = "macos")]
mod b_frames {
    use std::ptr::NonNull;

    use lightair_encode::apple::VideoEncoder;
    use objc2_core_foundation::CFRetained;
    use objc2_core_video::{
        CVPixelBuffer, CVPixelBufferGetBaseAddress, CVPixelBufferGetBytesPerRow, CVPixelBufferGetHeight,
        CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags, CVPixelBufferPool, CVPixelBufferUnlockBaseAddress,
    };

    use super::*;

    const BW: u32 = 192;
    const BH: u32 = 108;

    /// An H.264 clip made by VideoToolbox with B-frames: pictures decoded out of the order they
    /// are shown in, the file's times offset by an edit list.
    fn h264_clip(dir: &Path, frames: usize, gop: u32) -> Option<Clip> {
        let got: Arc<Mutex<Vec<EncodedVideo>>> = Arc::default();
        let sink = got.clone();
        let mut settings = VideoSettings::recording(VideoCodec::H264, BW, BH, 30, 4000);
        settings.keyframe_interval_s = gop as f32 / 30.0;
        settings.realtime = false;
        let enc = VideoEncoder::new(
            settings,
            Box::new(move |o| {
                if let VideoOutput::Packet(p) = o {
                    sink.lock().unwrap().push(p);
                }
            }),
        )
        .ok()?;
        let pool = enc.pixel_buffer_pool()?;
        for i in 0..frames {
            let mut out: *mut CVPixelBuffer = std::ptr::null_mut();
            let rc = unsafe { CVPixelBufferPool::create_pixel_buffer(None, &pool, NonNull::from(&mut out)) };
            assert_eq!(rc, 0, "a buffer from the pool");
            let buffer = unsafe { CFRetained::from_raw(NonNull::new(out).unwrap()) };
            unsafe { CVPixelBufferLockBaseAddress(&buffer, CVPixelBufferLockFlags(0)) };
            let base = CVPixelBufferGetBaseAddress(&buffer) as *mut u8;
            let (stride, rows) = (CVPixelBufferGetBytesPerRow(&buffer), CVPixelBufferGetHeight(&buffer));
            let luma = numbered(i, BW as usize, BH as usize);
            for row in 0..rows {
                for px in 0..BW as usize {
                    let g = luma[row * BW as usize + px];
                    // BGRA, grey
                    unsafe { std::slice::from_raw_parts_mut(base.add(row * stride + px * 4), 4) }
                        .copy_from_slice(&[g, g, g, 255]);
                }
            }
            unsafe { CVPixelBufferUnlockBaseAddress(&buffer, CVPixelBufferLockFlags(0)) };
            enc.encode(&buffer, i as i64 * 1_000_000_000 / 30, i == 0).ok()?;
        }
        enc.flush();
        let packets = got.lock().unwrap().clone();
        if packets.len() != frames {
            return None;
        }
        let reordered = packets.iter().any(|p| p.dts_ns != p.pts_ns);
        assert!(reordered, "the test needs B-frames: decode times differ from shown times");
        let path = write_mp4(dir, "bframes.mp4", &packets);
        Some(Clip { path, frames })
    }

    #[test]
    fn frames_with_b_frames_and_an_edit_list_are_each_where_they_are_shown() {
        let dir = tempfile::tempdir().unwrap();
        let Some(clip) = h264_clip(dir.path(), 40, 15) else {
            eprintln!("no H.264 encoder here; skipping");
            return;
        };
        let mut d = lightair_media::demux::open(&clip.path).unwrap();
        let first = d.read().unwrap().unwrap();
        assert!(
            first.dts < first.pts,
            "the first picture is decoded before it is shown: B-frames ({} then {})",
            first.dts,
            first.pts
        );
        let t = times(&clip);
        // shown from time zero in the order they were made, evenly
        assert!(t[0] >= 0, "nothing before the start");
        assert!(t.windows(2).all(|w| w[0] < w[1]), "in the order shown: {t:?}");
        let n = clip.frames;
        assert_frames_at(&clip, &fresh(&clip, "b-fwd"), &(0..n).collect::<Vec<_>>(), "forwards");
        assert_frames_at(&clip, &fresh(&clip, "b-back"), &(0..n).rev().collect::<Vec<_>>(), "backwards");
        assert_frames_at(&clip, &fresh(&clip, "b-shuffled"), &shuffled(n), "shuffled");
    }
}

// ---------------------------------------------------------------------------------------------
// Sound

/// Pseudo-random 16-bit samples, `frames` of `channels`.
fn noise(frames: usize, channels: usize) -> Vec<i16> {
    let mut seed = 0x9E37_79B9_7F4A_7C15u64;
    (0..frames * channels)
        .map(|_| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            ((seed >> 40) as i16) / 2
        })
        .collect()
}

fn wav_file(dir: &Path, name: &str, rate: u32, channels: u16, samples: &[i16]) -> Arc<Media> {
    let data: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
    let path = dir.join(name);
    std::fs::write(&path, wav(16, channels, rate, &data)).unwrap();
    reader::open(&path).unwrap()
}

fn as_floats(s: &[i16]) -> Vec<f32> {
    s.iter().map(|&v| v as f32 / 32768.0).collect()
}

#[test]
fn a_range_of_sound_is_the_samples_a_whole_decode_has_there_at_every_rate_and_channel_count() {
    let dir = tempfile::tempdir().unwrap();
    let frames = 5 * 44_100 + 123;
    let source = noise(frames, 2);
    let m = wav_file(dir.path(), "noise.wav", 44_100, 2, &source);
    let t = m.audio_tracks().next().unwrap().index;
    for (rate, channels) in [(44_100u32, 2u16), (48_000, 2), (48_000, 1), (22_050, 2), (16_000, 1)] {
        let whole = m.audio(t, rate, channels).unwrap();
        let c = channels as usize;
        let expected_frames = (frames as u64 * rate as u64).div_ceil(44_100) as usize;
        assert_eq!(whole.len() / c, expected_frames, "{rate} Hz: as long as the source lasts");
        let end = expected_frames as u64;
        // the start, odd places, across 10 s windows' worth of frames, and the end and beyond it
        for (from, n) in
            [(0u64, 1000usize), (1, 777), (4_099, 5_001), (rate as u64 * 2 + 17, 20_000), (end - 300, 1_000)]
        {
            let got = m.audio_range(t, rate, channels, from, n).unwrap();
            let a = from as usize * c;
            let want = &whole[a.min(whole.len())..(a + n * c).min(whole.len())];
            assert_eq!(got.len(), want.len(), "{rate} Hz x{channels}, {n} frames from {from}: length");
            let worst = got.iter().zip(want).map(|(x, y)| (x - y).abs()).fold(0f32, f32::max);
            let allowed = if rate == 44_100 && channels == 2 { 0.0 } else { 1e-4 };
            assert!(worst <= allowed, "{rate} Hz x{channels}, {n} frames from {from}: differs by {worst}");
        }
        if rate == 44_100 && channels == 2 {
            assert_eq!(whole, as_floats(&source), "the source's own samples, not one changed");
        }
    }
}

#[test]
fn a_long_track_decoded_in_parts_joins_without_a_seam_at_the_rate_it_has_and_at_another() {
    let dir = tempfile::tempdir().unwrap();
    // a little over 60 s: long enough to be decoded in parts on a machine with several cores
    let rate = 8_000u32;
    let frames = 61 * rate as usize + 55;
    let tone: Vec<i16> = (0..frames)
        .map(|n| (12_000.0 * (std::f64::consts::TAU * 200.0 * n as f64 / rate as f64).sin()).round() as i16)
        .collect();
    let m = wav_file(dir.path(), "long.wav", rate, 1, &tone);
    let t = m.audio_tracks().next().unwrap().index;
    assert_eq!(m.audio(t, rate, 1).unwrap(), as_floats(&tone), "the same rate: every sample as it is");

    let to = 12_000u32;
    let up = m.audio(t, to, 1).unwrap();
    assert_eq!(
        up.len(),
        (frames as u64 * to as u64 / rate as u64) as usize
            + usize::from(!(frames as u64 * to as u64).is_multiple_of(rate as u64))
    );
    // the ideal tone at the new rate, except a few ms at each end where a resampler has no
    // neighbours: a seam at a part's join would show as a jump
    let edge = 100;
    let worst = (edge..up.len() - edge)
        .map(|n| {
            let ideal = 12_000.0 / 32768.0 * (std::f64::consts::TAU * 200.0 * n as f64 / to as f64).sin();
            (up[n] as f64 - ideal).abs()
        })
        .fold(0f64, f64::max);
    assert!(worst < 2e-3, "the tone is off by {worst} somewhere");
}

#[cfg(target_os = "macos")]
mod apple_sound {
    use lightair_encode::apple::AudioEncoder;
    use lightair_encode::encoder::AudioSettings;

    use super::*;

    /// A sound file from AudioToolbox's encoder: silence for `onset` frames, then 440 Hz at 0.5.
    fn encoded(dir: &Path, name: &str, settings: AudioSettings, frames: usize, onset: usize) -> Arc<Media> {
        let mut enc = AudioEncoder::new(settings).expect("an encoder");
        let format = enc.format().clone();
        let tone: Vec<f32> = (0..frames)
            .flat_map(|n| {
                let v = if n < onset {
                    0.0
                } else {
                    // whole 16-bit steps, so a lossless encoder can keep them exactly
                    let s = 0.5 * (std::f64::consts::TAU * 440.0 * (n - onset) as f64 / 48_000.0).sin();
                    (s * 32768.0).round() as f32 / 32768.0
                };
                [v, v]
            })
            .collect();
        let origin = 5_000_000_000i64;
        let mut packets = Vec::new();
        for (k, block) in tone.chunks(2 * 4800).enumerate() {
            packets.extend(enc.encode(block, origin + (k * 4800) as i64 * 1_000_000_000 / 48_000).unwrap());
        }
        packets.extend(enc.flush().unwrap());
        let path = dir.join(name);
        let mut rec = Recorder::create(
            &path,
            Container::M4a,
            vec![TrackSpec::new(TrackFormat::Audio(format))],
            RecorderOptions::default(),
        )
        .unwrap();
        for p in &packets {
            rec.write(0, p.packet()).unwrap();
        }
        rec.set_audio_length(0, frames as u64);
        rec.finish().unwrap();
        reader::open(&path).unwrap()
    }

    #[test]
    fn the_priming_of_aac_is_cut_off_so_sound_starts_where_it_was_made_and_lasts_as_long() {
        let dir = tempfile::tempdir().unwrap();
        let (frames, onset) = (96_000, 48_000);
        let m = encoded(dir.path(), "aac.m4a", AudioSettings::aac(192), frames, onset);
        let t = m.audio_tracks().next().unwrap().index;
        let got = m.audio(t, 48_000, 2).unwrap();
        assert_eq!(got.len() / 2, frames, "as long as what was encoded, not its padding");
        let first_loud = got.chunks(2).position(|f| f[0].abs() > 0.25).expect("the tone is there");
        // the encoder's own pre-echo is under a window; a priming left in would be 2112 late
        assert!(first_loud.abs_diff(onset) < 300, "the tone starts at {first_loud}, made to start at {onset}");
    }

    #[test]
    fn lossless_sound_read_in_ranges_is_the_samples_that_were_encoded() {
        let dir = tempfile::tempdir().unwrap();
        let (frames, onset) = (3 * 48_000 + 480, 10_000);
        let m = encoded(dir.path(), "alac.m4a", AudioSettings::alac(48_000, 2, 16), frames, onset);
        let t = m.audio_tracks().next().unwrap().index;
        let whole = m.audio(t, 48_000, 2).unwrap();
        assert_eq!(whole.len() / 2, frames);
        for (from, n) in [(0usize, 5_000usize), (4_095, 3), (4_096, 4_096), (100_001, 30_000), (frames - 99, 99)] {
            let got = m.audio_range(t, 48_000, 2, from as u64, n).unwrap();
            assert_eq!(got, whole[from * 2..(from + n) * 2], "{n} frames from {from}");
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Real-time media: streaming cursors, seamless loops, speed, exact frame times, VP9 with alpha

const MS: i64 = 1_000_000;

/// The frame numbers a real-time source shows at each clock time of `clocks`, a frame run
/// (the same frame shown on and on) counted once.
fn runs(rt: &mut RealTime, clocks: impl Iterator<Item = i64>) -> Vec<usize> {
    let mut out: Vec<usize> = Vec::new();
    for t in clocks {
        let n = which(&rt.frame(t).unwrap().expect("a frame"));
        if out.last() != Some(&n) {
            out.push(n);
        }
    }
    out
}

#[test]
fn a_streaming_cursor_gives_every_frame_once_in_order_as_a_cached_one_does() {
    let dir = tempfile::tempdir().unwrap();
    let Some(clip) = vp9_clip(dir.path(), "stream.mp4", 45, 15, (30, 1)) else { return };
    let want = times(&clip);
    let m = fresh(&clip, "stream");
    let mut v = m.video_streaming(cpu()).unwrap();
    let mut got = Vec::new();
    while let Some(f) = v.next_frame().unwrap() {
        got.push((which(&f), f.pts));
        assert!(got.len() <= clip.frames, "it ends");
    }
    assert_eq!(got, (0..45).zip(want.iter().copied()).collect::<Vec<_>>());
    // a streaming cursor still seeks, forwards and back, to the frame asked for
    let mut v = m.video_streaming(cpu()).unwrap();
    for i in [30, 3, 44, 0, 17] {
        assert_eq!(which(&v.frame_at(want[i]).unwrap().unwrap()), i, "frame {i}");
    }
}

#[test]
fn a_frames_start_time_in_nanoseconds_rounded_up_shows_that_frame_at_every_frame_rate() {
    let dir = tempfile::tempdir().unwrap();
    for (name, fps) in [("e30.mp4", (30, 1)), ("e2997.mp4", (30_000, 1001)), ("e25.mp4", (25, 1)), ("e24.mp4", (24, 1))]
    {
        let Some(clip) = vp9_clip(dir.path(), name, 40, 10, fps) else { return };
        let m = fresh(&clip, name);
        let mut v = m.video_streaming(cpu()).unwrap();
        let tb = v.timebase();
        for (i, pts) in times(&clip).into_iter().enumerate() {
            // a frame's tick in nanoseconds is rounded, so can fall a nanosecond short: one more
            // is where a clock reads it
            let at = tb.to_ns(pts) + 1;
            assert_eq!(which(&v.frame_at_ns(at).unwrap().unwrap()), i, "{name}: frame {i} at {at} ns");
            let before = v.frame_at_ns(at - 2 * MS).unwrap().unwrap();
            assert_eq!(which(&before), i.saturating_sub(1), "{name}: 2 ms before frame {i}");
        }
    }
}

#[test]
fn a_real_time_source_is_due_to_show_each_next_frame_at_the_clock_time_its_own_time_comes() {
    let dir = tempfile::tempdir().unwrap();
    for (name, fps, speed) in [("n30.mp4", (30, 1), 1.0), ("n2997.mp4", (30_000, 1001), 1.0), ("n25.mp4", (25, 1), 1.5)]
    {
        let Some(clip) = vp9_clip(dir.path(), name, 30, 10, fps) else { return };
        let video = fresh(&clip, name).video_streaming(cpu()).unwrap();
        let tb = video.timebase();
        let mut rt = RealTime::new(video, 5 * MS, speed, false);
        let mut at = 5 * MS;
        for i in 0..29 {
            let f = rt.frame(at).unwrap().unwrap();
            assert_eq!(which(&f), i, "{name}: frame {i} shown at {at}");
            // a source waits for the clock time its next frame's own time comes (a nanosecond
            // more, as rounded up): the frame's own end while the next one isn't decoded yet
            let next = rt.next_ns().unwrap_or_else(|| tb.to_ns(f.pts + f.duration));
            let due = rt.clock_at(next + 1, at);
            assert_eq!(
                which(&rt.frame(due - MS).unwrap().unwrap()),
                i,
                "{name}: a millisecond before frame {} is due",
                i + 1
            );
            assert_eq!(which(&rt.frame(due).unwrap().unwrap()), i + 1, "{name}: frame {} when it is due", i + 1);
            at = due;
        }
    }
}

#[test]
fn a_looping_source_goes_round_with_no_frame_missing_or_repeated_and_starts_each_round_at_the_first() {
    let dir = tempfile::tempdir().unwrap();
    let Some(clip) = vp9_clip(dir.path(), "loop.mp4", 20, 10, (30, 1)) else { return };
    let start = 7_000_000_000;
    let mut rt = RealTime::new(fresh(&clip, "loop").video(cpu()).unwrap(), start, 1.0, true);
    // four rounds of 2/3 s, a millisecond at a time
    let seen = runs(&mut rt, (0..2_700).map(|ms| start + ms * MS + 500_000));
    let want: Vec<usize> = (0..4).flat_map(|_| 0..20).collect();
    assert_eq!(&seen[..seen.len().min(80)], &want[..seen.len().min(80)], "the frames in order, round after round");
    assert!(seen.len() >= 79, "four rounds were shown: {seen:?}");
    assert!(!rt.ended(start + 600_000 * MS), "a loop never ends");

    // a clock that jumps whole rounds ahead lands on the frame it is at
    let late = start + 5 * 2_000 * MS / 3 + 350 * MS;
    assert_eq!(which(&rt.frame(late).unwrap().unwrap()), 10, "5 rounds and 350 ms in");
    // and the round after it still begins with the first frame
    let next_round = start + 6 * 2_000 * MS / 3 + 5 * MS;
    assert_eq!(which(&rt.frame(next_round).unwrap().unwrap()), 0);
}

#[test]
fn a_source_restarted_after_it_played_to_its_end_plays_again_from_the_first_frame_in_order() {
    let dir = tempfile::tempdir().unwrap();
    let Some(clip) = vp9_clip(dir.path(), "again.mp4", 20, 10, (30, 1)) else { return };
    let mut rt = RealTime::new(fresh(&clip, "again").video(cpu()).unwrap(), 0, 1.0, false);
    let first = runs(&mut rt, (0..600).map(|ms| ms * MS + 500_000));
    assert_eq!(first, (0..18).collect::<Vec<_>>(), "the first 600 ms");
    assert!(rt.frame(2_000 * MS).unwrap().is_none() && rt.ended(2_000 * MS), "played to the end");
    rt.restart(10_000 * MS);
    assert!(!rt.ended(10_000 * MS + 5 * MS));
    let again = runs(&mut rt, (0..660).map(|ms| 10_000 * MS + ms * MS + 500_000));
    assert_eq!(again, (0..20).collect::<Vec<_>>(), "all of it again, from the first frame");
}

#[test]
fn at_150_percent_a_source_shows_one_and_a_half_times_the_frames_a_clock_second() {
    let dir = tempfile::tempdir().unwrap();
    let Some(clip) = vp9_clip(dir.path(), "speed.mp4", 90, 15, (30, 1)) else { return };
    let per_second = |tag: &str, speed: f64| {
        let mut rt = RealTime::new(fresh(&clip, tag).video(cpu()).unwrap(), 0, speed, false);
        runs(&mut rt, (0..1_000).map(|ms| ms * MS + 500_000)).len()
    };
    assert_eq!(per_second("one", 1.0), 30);
    // (a frame at each end of the second may fall either side of it)
    let fast = per_second("fast", 1.5);
    assert!((44..=46).contains(&fast), "{fast} frames in a clock second at 150%");
    // slowed down mid-way: from where it was, a clock second is 0.5 s of the clip
    let mut rt = RealTime::new(fresh(&clip, "slow").video(cpu()).unwrap(), 0, 1.0, false);
    rt.set_speed(0.5, 1_000 * MS);
    // (1 s at normal speed, then 2 s at half speed: 2 s in)
    assert_eq!(which(&rt.frame(3_000 * MS + 500_000).unwrap().unwrap()), 60);
}

#[test]
fn vp9_with_alpha_read_through_the_reader_keeps_its_alpha_plane() {
    let dir = tempfile::tempdir().unwrap();
    let spec = crate::clips::Spec { alpha: true, ..crate::clips::Spec::new(8, 4) };
    let Some(_clip) = crate::clips::vp9(dir.path(), "alpha.webm", &spec) else { return };
    let m = reader::open(&dir.path().join("alpha.webm")).unwrap();
    assert!(m.video_track().unwrap().video.as_ref().unwrap().alpha, "the track says it has alpha");
    let mut v = m.video_streaming(cpu()).unwrap();
    let mut n = 0;
    while let Some(f) = v.next_frame().unwrap() {
        let Pixels::Cpu(img) = &f.image.pixels else { panic!("a picture in memory") };
        assert_eq!(img.format, lightair_media::decode::PixelFormat::YuvaPlanar { depth: 8, chroma_shift: (1, 1) });
        assert_eq!(img.planes.len(), 4, "Y, Cb, Cr and alpha");
        let alpha = &img.planes[3];
        let at = |x: usize, y: usize| alpha.data[y * alpha.stride + x];
        // opaque on the left, clear top right, half bottom right
        assert!(at(20, 40) >= 250 && at(120, 20) <= 5 && at(120, 70).abs_diff(128) <= 6, "frame {n}");
        n += 1;
    }
    assert_eq!(n, 8);
}
