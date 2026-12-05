//! Proxies and reversed clips on Lightair's own reader and encoders (HEVC: VideoToolbox, so
//! macOS only here).
#![cfg(target_os = "macos")]

use lightair_encode::apple::{AudioEncoder, AudioSettings};
use lightair_encode::{Container, Recorder, RecorderOptions, TrackFormat, TrackSpec};
use lightair_media::{Codec, Rotation, TrackKind};
use lightair_render::proxy::{make_proxy_native, reverse};

use crate::support::{self, number, numbered_clip, open, pictures, read_all, sound, track, turned, vp9_mp4};

#[test]
fn a_proxy_is_fitted_in_1080p_upright_with_a_keyframe_at_least_every_half_second() {
    support::setup();
    let dir = tempfile::tempdir().unwrap();
    // a phone's portrait video on its side: stored 600×2400 (light along its top edge), turned
    // a quarter clockwise to be shown 2400×600, with the light along its right edge
    let (w, h) = (600usize, 2400usize);
    let pictures_in: Vec<Vec<u8>> =
        (0..31).map(|_| (0..w * h).map(|i| if i / w < 300 { 220 } else { 40 }).collect()).collect();
    let Some(stored) = vp9_mp4(&dir.path().join("stored.mp4"), w as u32, h as u32, 60, &pictures_in) else { return };
    let source = turned(&stored, 90, "portrait.mp4");
    if lightair_render::shared_gpu().is_err() {
        eprintln!("no GPU here; skipping");
        return;
    }
    let proxy = dir.path().join("proxy.mp4");
    make_proxy_native(&source, &proxy, 1_033, |_| true).unwrap();

    let mut d = open(&proxy);
    let v = track(&*d, TrackKind::Video).unwrap();
    let info = v.video.clone().unwrap();
    assert_eq!(v.codec, Codec::Hevc);
    assert_eq!((info.width, info.height, info.rotation), (1920, 480, Rotation::None), "fitted, stored upright");
    // in the order shown (the proxy's pictures are reordered: B-frames)
    let mut shown: Vec<(i64, bool)> =
        read_all(&mut *d).iter().filter(|p| p.track == v.index).map(|p| (p.pts, p.keyframe)).collect();
    shown.sort_unstable();
    let keys: Vec<usize> = shown.iter().enumerate().filter(|(_, s)| s.1).map(|(i, _)| i).collect();
    assert_eq!(shown.len(), 31, "every frame");
    // never more than half a second (15 frames) from one keyframe to the next, or to the end
    let gaps: Vec<usize> = keys.windows(2).map(|k| k[1] - k[0]).chain([31 - keys[keys.len() - 1]]).collect();
    assert!(keys[0] == 0 && gaps.iter().all(|&g| g <= 15), "keyframes at {keys:?}");
    let first = &pictures(&proxy)[0];
    let column = |x: usize| (0..first.h).map(|y| first.y[y * first.w + x] as f64).sum::<f64>() / first.h as f64;
    let (left, right) = (column(100) / (1 << (first.depth - 8)) as f64, column(1900) / (1 << (first.depth - 8)) as f64);
    assert!(right > 150.0 && left < 80.0, "the light edge on the right: left {left:.0}, right {right:.0}");
}

#[test]
fn a_reversed_clip_plays_its_frames_last_first_and_its_sound_backwards() {
    support::setup();
    let dir = tempfile::tempdir().unwrap();
    let Some(clip) = numbered_clip(dir.path(), 30) else { return };
    if lightair_render::shared_gpu().is_err() {
        eprintln!("no GPU here; skipping");
        return;
    }
    // the numbered pictures with sound: a tone for the first half second, then silence
    let source = dir.path().join("with-sound.mp4");
    let mut aac = AudioEncoder::new(AudioSettings::aac(128)).unwrap();
    let pcm: Vec<f32> = (0..48_000)
        .flat_map(|n| {
            let v = if n < 24_000 { 0.3 * (n as f32 * 440.0 * std::f32::consts::TAU / 48_000.0).sin() } else { 0.0 };
            [v, v]
        })
        .collect();
    let mut packets = aac.encode(&pcm, 0).unwrap();
    packets.extend(aac.flush().unwrap());
    let mut d = open(&clip);
    let v = track(&*d, TrackKind::Video).unwrap();
    let pictures_in = read_all(&mut *d);
    let video_format = lightair_encode::VideoFormat::with_config(
        lightair_encode::VideoCodec::Vp9,
        64,
        48,
        (30, 1),
        v.config.to_vec(),
        lightair_encode::Color::BT709,
    );
    let tracks = vec![
        TrackSpec::new(TrackFormat::Video(video_format)),
        TrackSpec::new(TrackFormat::Audio(aac.format().clone())),
    ];
    let mut rec = Recorder::create(&source, Container::Mp4, tracks, RecorderOptions::default()).unwrap();
    for p in &pictures_in {
        let pts = v.timebase.to_ns(p.pts);
        rec.write(0, lightair_encode::Packet::video(&p.data, lightair_encode::NalLayout::Raw, pts, p.keyframe))
            .unwrap();
    }
    for a in &packets {
        rec.write(1, a.packet()).unwrap();
    }
    rec.set_audio_length(1, 48_000);
    rec.finish().unwrap();

    let out = dir.path().join("reversed.mp4");
    reverse(&source, None, true, (0, 1_000), &out).unwrap();
    assert_eq!(track(&*open(&out), TrackKind::Video).unwrap().codec, Codec::Hevc, "made by Lightair's own encoder");
    let shown: Vec<usize> = pictures(&out).iter().map(number).collect();
    assert_eq!(shown, (0..30).rev().collect::<Vec<_>>(), "the frames last first");
    let (_, s) = sound(&out);
    let rms = |part: &[f32]| (part.iter().map(|x| x * x).sum::<f32>() / part.len().max(1) as f32).sqrt();
    let n = s.len();
    let (start, end) = (rms(&s[..n * 4 / 10]), rms(&s[n * 6 / 10..]));
    assert!(start < 0.01 && end > 0.1, "silence first, the tone last: {start:.3} then {end:.3}");
}
