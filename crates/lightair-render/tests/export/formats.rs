//! Each kind of export as a viewer or an editor opens it: its codec, size, every frame in order,
//! its colour tag and its sound's length; sound brought to its loudness; 10-bit pictures that
//! really have 10 bits; transparency kept.

use std::path::{Path, PathBuf};

use lightair_media::still::still_frames;
use lightair_media::{Codec, Colour, TrackKind};
use lightair_render::exporter::{ExportSettings, PRESETS};
use lightair_render::loudness::{CEILING_DB, Meter};
use lightair_render::sequence::{Media, Project, Transform};

use crate::support::{
    self, Pic, export, frames_long, number, numbered_clip, open, pictures, read_all, renderer, sound, track,
};

fn preset(name: &str) -> ExportSettings {
    PRESETS.iter().find(|(n, _, _)| *n == name).unwrap_or_else(|| panic!("a preset called {name}")).2
}

/// Whether this platform encodes AAC and Opus (AudioToolbox, Media Foundation).
const PLATFORM_SOUND: bool = cfg!(any(target_os = "macos", windows));

/// A second of a stereo 440 Hz tone at −20 dBFS, as a WAV.
fn tone(dir: &Path) -> PathBuf {
    let path = dir.join("tone.wav");
    let s: Vec<f32> =
        (0..48_000).flat_map(|n| [0.1 * (n as f32 * 440.0 * std::f32::consts::TAU / 48_000.0).sin(); 2]).collect();
    lightair_render::sound::write_wav(&path, &s, 48_000).unwrap();
    path
}

/// A 128×96 canvas at 30 fps: a second of numbered frames over a second of tone.
fn numbered_project(dir: &Path) -> Option<Project> {
    support::setup();
    let clip = numbered_clip(dir, 30)?;
    let mut p = Project::new("", (128, 96), 30);
    let mut s = p.first_mut();
    let v = s.add_media(Media::from_file(&clip).unwrap());
    s.append(v).unwrap();
    let t = s.add_media(Media::from_file(&tone(dir)).unwrap());
    s.place(t, 0, None).unwrap();
    Some(p)
}

#[test]
fn each_container_holds_its_codec_size_every_frame_in_order_its_colour_and_its_sound() {
    let dir = tempfile::tempdir().unwrap();
    let Some(p) = numbered_project(dir.path()) else { return };
    let Some(mut r) = renderer(&p) else { return };
    let quiet = |s: ExportSettings| if PLATFORM_SOUND { s } else { ExportSettings { audio: None, ..s } };
    // (what, settings, the codec read back, whether Lightair decodes it here)
    let mut cases = vec![
        ("WebM", quiet(preset("Web (WebM)")), Codec::Vp9, true),
        ("AV1", quiet(preset("AV1")), Codec::Av1, true),
        ("archive", preset("Archive (lossless)"), Codec::Ffv1, false),
    ];
    if cfg!(target_os = "macos") {
        use lightair_media::packet::ProResKind;
        cases.push(("standard", preset("Standard"), Codec::H264, true));
        cases.push(("small", preset("Small file"), Codec::Hevc, true));
        cases.push(("ProRes", preset("ProRes 422 HQ"), Codec::ProRes(ProResKind::Hq), true));
    }
    for (what, s, codec, decodes) in cases {
        if (codec == Codec::Vp9 && !lightair_vpx::AVAILABLE) || (codec == Codec::Av1 && !lightair_svtav1::AVAILABLE) {
            eprintln!("{what}: no encoder in this build; skipping");
            continue;
        }
        let out = export(&mut r, dir.path(), what, &s, (0, 1_000));
        let mut d = open(&out);
        let v = track(&*d, TrackKind::Video).expect("a picture track");
        let info = v.video.clone().unwrap();
        assert_eq!(v.codec, codec, "{what}");
        assert_eq!((info.width, info.height), (128, 96), "{what}");
        // the canvas's own colour: BT.709 primaries and matrix, limited range, and the sRGB transfer
        // (13, not BT.709's 1: players would show it lighter than the canvas); the lossless archive
        // keeps the drawn RGB itself: same primaries and transfer, no matrix, full range
        let colour = if codec == Codec::Ffv1 {
            Colour { primaries: 1, transfer: 13, matrix: 0, full_range: true }
        } else {
            Colour { primaries: 1, transfer: 13, matrix: 1, full_range: false }
        };
        assert_eq!(info.colour, colour, "{what}: its colour tag");
        let packets = read_all(&mut *d);
        assert_eq!(packets.iter().filter(|p| p.track == v.index).count(), 30, "{what}: a second at 30 fps");
        if decodes {
            let shown: Vec<usize> = pictures(&out).iter().map(number).collect();
            assert_eq!(shown, (0..30).collect::<Vec<_>>(), "{what}: every frame, in order");
        }
        if s.audio.is_some() {
            let (a, samples) = sound(&out);
            let len = frames_long(&a, 48_000);
            // Matroska and WebM time their sound in whole milliseconds; WebM's Opus is read back
            // short by its pre-skip, a writer bug tested on its own in lightair-encode
            // (`opus_in_webm_is_as_long_as_its_input`)
            let short = if codec == Codec::Vp9 { 7 * 48 } else { 0 };
            assert!((len - 48_000).abs() <= 48 + short, "{what}: {len} frames of sound for a second");
            let rms = (samples.iter().map(|x| x * x).sum::<f32>() / samples.len() as f32).sqrt();
            assert!((0.05..0.09).contains(&rms), "{what}: the tone at its level, RMS {rms}");
        }
    }
}

/// Four seconds of a quiet tone with a loud click every half second (peaks far above its
/// loudness, so reaching a loudness needs the limiter), as a WAV.
fn peaky(dir: &Path) -> PathBuf {
    let path = dir.join("peaky.wav");
    let s: Vec<f32> = (0..4 * 48_000)
        .flat_map(|n| {
            let t = n as f32 / 48_000.0;
            let click = if t % 0.5 < 0.002 { 0.9 * (t * 3000.0 * std::f32::consts::TAU).sin() } else { 0.0 };
            [0.03 * (t * 440.0 * std::f32::consts::TAU).sin() + click; 2]
        })
        .collect();
    lightair_render::sound::write_wav(&path, &s, 48_000).unwrap();
    path
}

#[test]
fn sound_alone_is_as_long_as_the_range_and_lossless_files_land_on_their_loudness() {
    support::setup();
    let dir = tempfile::tempdir().unwrap();
    let mut p = Project::new("", (128, 96), 30);
    let mut s = p.first_mut();
    let m = s.add_media(Media::from_file(&peaky(dir.path())).unwrap());
    s.place(m, 0, None).unwrap();
    let Some(mut r) = renderer(&p) else { return };
    let mut cases = vec![("Audio (WAV)", true), ("Audio (FLAC)", true)];
    if cfg!(target_os = "macos") {
        cases.push(("Podcast", false));
    }
    for (name, lossless) in cases {
        let s = preset(name);
        let out = export(&mut r, dir.path(), "sound", &s, (0, 3_000));
        let (t, samples) = sound(&out);
        assert_eq!(frames_long(&t, 48_000), 144_000, "{name}: three seconds, to the sample");
        if lossless {
            // what the file holds measures at the target (the plan's ±0.1 LU), under the ceiling;
            // AAC's own coding moves both a little, so the M4A is measured by its length only
            let mut meter = Meter::new(48_000);
            meter.push(&samples);
            let l = meter.loudness();
            let target = s.loudness.lufs().unwrap();
            let got = l.integrated.unwrap();
            assert!((got - target).abs() <= 0.1, "{name}: {got} LUFS for {target}");
            assert!(l.true_peak_db <= CEILING_DB + 0.05, "{name}: true peak {} dBTP", l.true_peak_db);
        }
    }
}

/// An RGBA picture's green channel as its luma (the numbered frames are grey).
fn green(rgba: &[u8], w: usize) -> Pic {
    let y = rgba.as_chunks::<4>().0.iter().map(|px| px[1] as u16).collect();
    Pic { w, h: rgba.len() / 4 / w, depth: 8, y, alpha: None }
}

#[test]
fn gifs_and_png_frames_show_the_frames_of_their_rate_in_order() {
    let dir = tempfile::tempdir().unwrap();
    let Some(p) = numbered_project(dir.path()) else { return };
    let Some(mut r) = renderer(&p) else { return };
    // a GIF at its 15 fps: every other frame
    let gif = export(&mut r, dir.path(), "anim", &preset("GIF"), (0, 1_000));
    let shown: Vec<usize> = still_frames(&gif).unwrap().map(|f| number(&green(f.unwrap().image.rgba(), 128))).collect();
    assert_eq!(shown, (0..15).map(|i| 2 * i).collect::<Vec<_>>(), "the GIF's frames");
    // PNG frames at the project's 30, from a renderer of their own (see the next test)
    let Some(mut r) = renderer(&p) else { return };
    let folder = export(&mut r, dir.path(), "frames", &preset("PNG frames"), (0, 1_000));
    let mut files: Vec<PathBuf> = std::fs::read_dir(&folder).unwrap().map(|e| e.unwrap().path()).collect();
    files.sort();
    let shown: Vec<usize> =
        files.iter().map(|f| number(&green(lightair_media::still::read_still(f).unwrap().rgba(), 128))).collect();
    assert_eq!(shown, (0..30).collect::<Vec<_>>(), "the PNG frames");
}

#[test]
fn a_second_export_at_another_rate_shows_every_frame_of_its_own_rate() {
    let dir = tempfile::tempdir().unwrap();
    let Some(p) = numbered_project(dir.path()) else { return };
    let Some(mut r) = renderer(&p) else { return };
    export(&mut r, dir.path(), "anim", &preset("GIF"), (0, 1_000));
    let folder = export(&mut r, dir.path(), "frames", &preset("PNG frames"), (0, 1_000));
    let mut files: Vec<PathBuf> = std::fs::read_dir(&folder).unwrap().map(|e| e.unwrap().path()).collect();
    files.sort();
    let shown: Vec<usize> =
        files.iter().map(|f| number(&green(lightair_media::still::read_still(f).unwrap().rgba(), 128))).collect();
    assert_eq!(shown, (0..30).collect::<Vec<_>>());
}

/// How many of a 10-bit picture's samples aren't a multiple of 4: none in an 8-bit picture
/// stretched to 10 bits.
fn fine_share(p: &Pic) -> f64 {
    p.y.iter().filter(|&&s| s % 4 != 0).count() as f64 / p.y.len() as f64
}

#[test]
fn ten_bit_exports_have_ten_bits_in_their_pictures() {
    support::setup();
    let dir = tempfile::tempdir().unwrap();
    // a grey ramp 64 samples wide, drawn 8 times as wide: the drawing's in-between values
    // need the low bits
    let ramp: Vec<u8> =
        (0..8).flat_map(|_| (0..64u32).flat_map(|x| [(x * 4) as u8, (x * 4) as u8, (x * 4) as u8, 255])).collect();
    let png = dir.path().join("ramp.png");
    lightair_encode::stills::png::write_rgba8(&png, 64, 8, &ramp, false, lightair_encode::stills::png::Effort::Fast)
        .unwrap();
    let mut p = Project::new("", (512, 64), 30);
    let mut s = p.first_mut();
    let m = s.add_media(Media::from_file(&png).unwrap());
    s.place(m, 0, None).unwrap();
    let Some(mut r) = renderer(&p) else { return };
    let mut cases = vec![];
    if lightair_svtav1::AVAILABLE {
        cases.push(("AV1", ExportSettings { ten_bit: true, audio: None, ..preset("AV1") }));
    }
    if cfg!(target_os = "macos") {
        cases.push(("HEVC Main 10", ExportSettings { ten_bit: true, audio: None, ..preset("Small file") }));
        cases.push(("ProRes 422 HQ", ExportSettings { audio: None, ..preset("ProRes 422 HQ") }));
    }
    for (what, s) in cases {
        let out = export(&mut r, dir.path(), "deep", &s, (0, 200));
        let info = track(&*open(&out), TrackKind::Video).unwrap().video.unwrap();
        assert_eq!(info.bit_depth, 10, "{what}: says 10 bits");
        let first = &pictures(&out)[0];
        assert_eq!(first.depth, 10, "{what}: decodes at 10 bits");
        let share = fine_share(first);
        assert!(share > 0.25, "{what}: only {:.0}% of samples use the low bits", share * 100.0);
    }
}

#[test]
fn transparent_exports_keep_what_is_see_through_and_what_is_solid() {
    support::setup();
    let dir = tempfile::tempdir().unwrap();
    let Some(clip) = numbered_clip(dir.path(), 10) else { return };
    // a small picture in the middle: around it, nothing
    let mut p = Project::new("", (128, 96), 30);
    let mut s = p.first_mut();
    let m = s.add_media(Media::from_file(&clip).unwrap());
    let c = s.append(m).unwrap();
    s.clip_mut(c).unwrap().transform = Transform { scale: 0.4, ..Transform::default() };
    let Some(mut r) = renderer(&p) else { return };
    let mut cases = vec![("WebM", ExportSettings { audio: None, ..preset("WebM (transparent)") })];
    if cfg!(target_os = "macos") {
        cases.push(("ProRes 4444", ExportSettings { audio: None, ..preset("ProRes 4444 (transparent)") }));
        cases.push(("HEVC", ExportSettings { audio: None, ..preset("HEVC (transparent)") }));
    }
    for (what, s) in cases {
        let out = export(&mut r, dir.path(), "clear", &s, (0, 300));
        assert!(track(&*open(&out), TrackKind::Video).unwrap().video.unwrap().alpha, "{what}: the track says alpha");
        for (i, pic) in pictures(&out).iter().enumerate() {
            let a = pic.alpha.as_ref().unwrap_or_else(|| panic!("{what}: frame {i} decoded without alpha"));
            let at = |x: usize, y: usize| a[y * pic.w + x];
            assert!(at(3, 3) < 0.02 && at(124, 92) < 0.02, "{what}: frame {i}'s corners are see-through");
            assert!(at(64, 48) > 0.98, "{what}: frame {i}'s middle is solid ({})", at(64, 48));
        }
    }
}
