//! What `NativeBackend` answers about a file and gives from it, as the Editor asks: what it
//! holds, the size it is shown at, one frame, thumbnails, sound; and `Chain`, which asks
//! Lightair's own reader first and FFmpeg when that refuses.

use std::path::Path;

use lightair_encode::stills::png::{self, Effort};
use lightair_encode::{AudioCodec, AudioFormat};
use lightair_encode::{Container, Packet, Recorder, RecorderOptions, TrackFormat, TrackSpec};
use lightair_render::media::{Backend, MediaError};
use lightair_render::native::{Chain, NativeBackend};

use crate::support::{self, H, W, clip, gpu, which};

fn wav(dir: &Path, name: &str, rate: u32, frames: usize) -> std::path::PathBuf {
    let data: Vec<u8> = (0..frames).flat_map(|n| ((n % 100) as i16 * 100).to_le_bytes()).collect();
    let mut f = b"RIFF".to_vec();
    f.extend_from_slice(&(36 + data.len() as u32).to_le_bytes());
    f.extend_from_slice(b"WAVEfmt ");
    f.extend_from_slice(&16u32.to_le_bytes());
    for v in [1u16, 1] {
        f.extend_from_slice(&v.to_le_bytes());
    }
    f.extend_from_slice(&rate.to_le_bytes());
    f.extend_from_slice(&(rate * 2).to_le_bytes());
    f.extend_from_slice(&2u16.to_le_bytes());
    f.extend_from_slice(&16u16.to_le_bytes());
    f.extend_from_slice(b"data");
    f.extend_from_slice(&(data.len() as u32).to_le_bytes());
    f.extend_from_slice(&data);
    let path = dir.join(name);
    std::fs::write(&path, f).unwrap();
    path
}

#[test]
fn a_video_is_listed_with_its_shown_size_length_and_exact_frame_rate() {
    let dir = tempfile::tempdir().unwrap();
    let Some(plain) = clip(dir.path(), "plain.mp4", 30, 10, (30, 1)) else { return };
    let c = NativeBackend.contents(&plain).unwrap();
    assert_eq!((c.video, c.audio, c.still, c.width, c.height), (true, false, false, W, H));
    assert!(c.duration_ms.abs_diff(1_000) <= 2, "{} ms", c.duration_ms);
    let p = NativeBackend.probe(&plain).unwrap();
    assert_eq!((p.width, p.height, p.fps), (W, H, 30.0));
    assert!(p.duration_ms.abs_diff(1_000) <= 2);

    let Some(ntsc) = clip(dir.path(), "ntsc.mp4", 30, 10, (30_000, 1001)) else { return };
    let fps = NativeBackend.probe(&ntsc).unwrap().fps;
    assert!((fps - 29.97).abs() < 0.001, "29.97, not {fps}");
}

#[test]
fn a_video_stored_on_its_side_is_listed_at_the_size_it_is_shown() {
    let dir = tempfile::tempdir().unwrap();
    let Some(flat) = clip(dir.path(), "flat.mp4", 10, 10, (30, 1)) else { return };
    for (degrees, shown) in [(90, (H, W)), (270, (H, W)), (180, (W, H))] {
        let file = support::turned(&flat, degrees, &format!("turned{degrees}.mp4"));
        let c = NativeBackend.contents(&file).unwrap();
        assert_eq!((c.width, c.height), shown, "turned {degrees}°: contents");
        let p = NativeBackend.probe(&file).unwrap();
        assert_eq!((p.width, p.height), shown, "turned {degrees}°: probe");
    }
}

#[test]
fn a_still_is_a_picture_of_its_own_size_read_back_as_it_was_written() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("still.png");
    // 4×3, opaque, each pixel its own colour
    let rgba: Vec<u8> = (0..12u8).flat_map(|n| [n * 20, 255 - n * 20, n * 7, 255]).collect();
    png::write_rgba8(&path, 4, 3, &rgba, true, Effort::Fast).unwrap();
    let c = NativeBackend.contents(&path).unwrap();
    assert_eq!((c.still, c.video, c.audio, c.width, c.height), (true, true, false, 4, 3));
    assert_eq!(NativeBackend.frame_at(&path, 0, (4, 3)).unwrap(), rgba);
}

#[test]
fn a_sound_file_is_listed_as_sound_with_its_length_and_no_picture() {
    let dir = tempfile::tempdir().unwrap();
    let path = wav(dir.path(), "tone.wav", 22_050, 33_075);
    let c = NativeBackend.contents(&path).unwrap();
    assert_eq!((c.video, c.audio, c.still, c.width, c.height), (false, true, false, 0, 0));
    assert_eq!(c.duration_ms, 1_500);
    assert!(NativeBackend.probe(&path).is_err(), "it has no picture to probe");
    assert_eq!(NativeBackend.audio_tracks(&path), ["Track 1"]);
    // the sound at the rate and channels asked for, as long as the file lasts there
    let at48 = NativeBackend.audio(&path, None, 48_000, 2).unwrap();
    assert_eq!(at48.len(), 72_000 * 2);
    let range = NativeBackend.audio_range(&path, None, 48_000, 2, 1_000, 500).unwrap();
    assert_eq!(range.len(), 500 * 2);
}

#[test]
fn a_files_sound_tracks_are_named_by_their_title_or_by_their_place() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("two.mka");
    let aac = || TrackFormat::Audio(AudioFormat::new(AudioCodec::Aac, 48_000, 2, 128, 2112));
    let tracks = vec![TrackSpec::new(aac()).named("Commentary"), TrackSpec::new(aac())];
    let mut rec = Recorder::create(&path, Container::Mkv, tracks, RecorderOptions::default()).unwrap();
    for n in 0..4 {
        for t in 0..2 {
            let at = 1_000_000_000_000 + n * 21_333_333;
            rec.write(t, Packet::audio(&[n as u8; 30], at)).unwrap();
        }
    }
    rec.finish().unwrap();
    assert_eq!(NativeBackend.audio_tracks(&path), ["Commentary", "Track 2"]);
}

#[test]
fn the_frame_at_a_millisecond_is_the_one_shown_during_it() {
    if !gpu() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let Some(path) = clip(dir.path(), "frames.mp4", 30, 10, (30, 1)) else { return };
    let frame = |ms| {
        let rgba = NativeBackend.frame_at(&path, ms, (W, H)).unwrap();
        assert_eq!(rgba.len(), (W * H * 4) as usize);
        which(&rgba, W as usize)
    };
    // frame n is shown from n/30 s (33.3 ms for frame 1): a frame that starts within a
    // millisecond is the one shown during it
    assert_eq!([frame(0), frame(32), frame(33), frame(34), frame(66), frame(67)], [0, 0, 1, 1, 2, 2]);
    // across the sync samples (every ten) and backwards
    assert_eq!([frame(900), frame(332), frame(333), frame(100), frame(999)], [27, 9, 10, 3, 29]);
    // scaled to another size, still that frame
    let big = NativeBackend.frame_at(&path, 700, (128, 96)).unwrap();
    assert_eq!(big.len(), 128 * 96 * 4);
    assert_eq!(which(&big, 128), 21);
}

#[test]
fn thumbnails_are_the_frames_at_every_step_or_the_sync_samples_before_them() {
    if !gpu() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let Some(path) = clip(dir.path(), "strip.mp4", 30, 10, (30, 1)) else { return };
    // BGRA: swap back to read the numbers
    let numbers = |thumbs: Vec<Vec<u8>>| -> Vec<usize> {
        thumbs
            .into_iter()
            .map(|mut t| {
                for p in t.as_chunks_mut::<4>().0 {
                    p.swap(0, 2);
                }
                assert_eq!(t.len(), (W * H * 4) as usize);
                which(&t, W as usize)
            })
            .collect()
    };
    let every_frame = numbers(NativeBackend.thumbnails(&path, 100, (W, H), false).unwrap());
    // (a last one may follow, at the clip's end)
    assert!(every_frame.len() >= 10, "{every_frame:?}");
    assert_eq!(every_frame[..10], (0..10).map(|k| k * 3).collect::<Vec<_>>(), "a frame every 100 ms");
    // from the sync samples only (frames 0, 10 and 20): the one at or before each step
    let keys = numbers(NativeBackend.thumbnails(&path, 250, (W, H), true).unwrap());
    assert_eq!(keys, [0, 0, 10, 20], "at 0, 250, 500 and 750 ms");
}

#[test]
fn the_chain_answers_from_lightairs_reader_and_leaves_to_ffmpeg_what_it_refuses() {
    let dir = tempfile::tempdir().unwrap();
    let Some(mine) = clip(dir.path(), "mine.mp4", 10, 10, (30, 1)) else { return };
    let chain = Chain::default();
    // a file it reads: the same answer as its own reader's, FFmpeg not asked
    assert_eq!(chain.contents(&mine).unwrap(), NativeBackend.contents(&mine).unwrap());

    // a format Lightair doesn't read (AVI), made by FFmpeg when there is one
    let Ok(ffmpeg) = lightair_render::media::ffmpeg() else {
        eprintln!("FFmpeg isn't installed; skipping the fallback");
        let avi = dir.path().join("x.avi");
        std::fs::write(&avi, b"RIFF\x24\0\0\0AVI ").unwrap();
        assert!(matches!(NativeBackend.contents(&avi), Err(MediaError::Failed(_) | MediaError::Unreadable(_))));
        return;
    };
    let avi = dir.path().join("old.avi");
    let made = std::process::Command::new(ffmpeg)
        .args(["-v", "error", "-y", "-f", "lavfi", "-i", "color=c=red:s=64x48:r=10:d=1", "-c:v", "mpeg4"])
        .arg(&avi)
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if !made {
        eprintln!("FFmpeg can't make an AVI here; skipping the fallback");
        return;
    }
    assert!(NativeBackend.contents(&avi).is_err(), "Lightair's own reader refuses AVI");
    let c = chain.contents(&avi).expect("FFmpeg answers instead");
    assert_eq!((c.video, c.width, c.height), (true, 64, 48));
}
