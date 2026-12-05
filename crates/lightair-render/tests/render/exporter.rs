//! A sequence exported with the export panel's settings: each container and codec, a size and
//! rate of its own, a stretch of time, sound only, frames; read back by Lightair's own reader.
//! Needs a GPU; VideoToolbox's codecs (H.264, HEVC, ProRes) are tested on macOS only, and AAC
//! and Opus where the platform encodes them.

use std::path::{Path, PathBuf};

use lightair_media::packet::{PcmFormat, ProResKind};
use lightair_media::{Codec, Timebase, Track, TrackKind};
use lightair_render::exporter::{AudioCodec, Container, ExportSettings, PRESETS, Rate, VideoCodec};
use lightair_render::seqrender::SequenceRenderer;
use lightair_render::sequence::{Media, Project, Transform};

use crate::readback::{open, track};
use crate::support::{RED, solid, tone};

/// Whether this platform encodes AAC and Opus (AudioToolbox, Media Foundation).
const PLATFORM_SOUND: bool = cfg!(any(target_os = "macos", windows));

/// What a file holds, as Lightair's reader reads it: its picture and sound tracks.
#[derive(Debug)]
struct Probed {
    video: Option<Track>,
    audio: Option<Track>,
}

impl Probed {
    fn video_codec(&self) -> Option<&Codec> {
        self.video.as_ref().map(|t| &t.codec)
    }

    fn audio_codec(&self) -> Option<&Codec> {
        self.audio.as_ref().map(|t| &t.codec)
    }

    fn size(&self) -> (u32, u32) {
        let v = self.video.as_ref().and_then(|t| t.video.as_ref()).expect("a picture track");
        (v.width, v.height)
    }

    fn fps(&self) -> f64 {
        let r = self.video.as_ref().and_then(|t| t.video.as_ref()).and_then(|v| v.frame_rate).expect("a frame rate");
        r.num as f64 / r.den.max(1) as f64
    }

    /// Rate and channels of its sound.
    fn sound(&self) -> (u32, u16) {
        let a = self.audio.as_ref().and_then(|t| t.audio.as_ref()).expect("a sound track");
        (a.rate, a.channels)
    }

    /// Its longest track's length.
    fn duration_ms(&self) -> i64 {
        [&self.video, &self.audio]
            .into_iter()
            .flatten()
            .filter_map(|t| t.duration.map(|d| t.timebase.rescale(d, Timebase::per_second(1_000))))
            .max()
            .unwrap_or(0)
    }
}

fn probed(path: &Path) -> Probed {
    let d = open(path);
    Probed { video: track(&*d, TrackKind::Video), audio: track(&*d, TrackKind::Audio) }
}

/// The ready-made settings of this name.
fn preset(name: &str) -> ExportSettings {
    PRESETS.iter().find(|(n, _, _)| *n == name).unwrap_or_else(|| panic!("a preset called {name}")).2
}

#[test]
fn every_kind_of_export() {
    let dir = tempfile::tempdir().unwrap();
    crate::sound_cache();
    let Some(red) = solid(dir.path(), "red.mp4", (640, 360), RED, 3) else { return };
    let tone = tone(dir.path(), "tone.wav", 440.0, 3.0);
    let mut seq_project = Project::new("", (640, 360), 30);
    let mut seq = seq_project.first_mut();
    let r = seq.add_media(Media::from_file(&red).unwrap());
    let t = seq.add_media(Media::from_file(&tone).unwrap());
    seq.append(r).unwrap();
    seq.place(t, 0, None).unwrap();
    let mut renderer = match SequenceRenderer::new(seq.view()) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("no renderer here ({e}); skipping");
            return;
        }
    };
    let all = (0, seq.duration_ms());
    let mut export = |name: &str, s: ExportSettings, range: (u64, u64)| -> PathBuf {
        let written =
            renderer.export_with(&dir.path().join(name), &s, range, |_| true).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert!(written.exists(), "{name}: {}", written.display());
        written
    };
    let quiet = |s: ExportSettings| if PLATFORM_SOUND { s } else { ExportSettings { audio: None, ..s } };

    if cfg!(target_os = "macos") {
        // the standard: H.264 and AAC, the project's size and rate
        let p = probed(&export("standard.mp4", ExportSettings::default(), all));
        assert_eq!((p.video_codec(), p.size(), p.audio_codec()), (Some(&Codec::H264), (640, 360), Some(&Codec::Aac)));
        assert!((p.fps() - 30.0).abs() < 0.01 && (p.duration_ms() - 3_000).abs() < 200, "{p:?}");

        // HEVC, by bitrate, a size and rate of its own (fitted), mono 44.1 kHz, software
        let s = ExportSettings {
            video: VideoCodec::Hevc,
            hardware: false,
            rate: Rate::Bitrate(2_000),
            size: Some((1280, 720)),
            fps: Some(25.0),
            sample_rate: 44_100,
            channels: 1,
            ..ExportSettings::default()
        };
        let p = probed(&export("hevc.mp4", s, all));
        assert_eq!((p.video_codec(), p.size(), p.sound()), (Some(&Codec::Hevc), (1280, 720), (44_100, 1)), "{p:?}");
        assert!((p.fps() - 25.0).abs() < 0.01, "{p:?}");

        // ProRes 422 HQ with 24-bit PCM (big-endian, as QuickTime's `in24` is), at 29.97
        let p = probed(&export("prores", ExportSettings { fps: Some(29.97), ..preset("ProRes 422 HQ") }, all));
        let in24 = Codec::Pcm(PcmFormat { bits: 24, float: false, big_endian: true, signed: true });
        assert_eq!((p.video_codec(), p.audio_codec()), (Some(&Codec::ProRes(ProResKind::Hq)), Some(&in24)), "{p:?}");
        assert!((p.fps() - 29.97).abs() < 0.01, "{p:?}");
    }

    // VP9 and Opus in WebM; only the second second
    if lightair_vpx::AVAILABLE {
        let p = probed(&export("web", quiet(preset("Web (WebM)")), (1_000, 2_000)));
        assert_eq!(p.video_codec(), Some(&Codec::Vp9), "{p:?}");
        if PLATFORM_SOUND {
            assert_eq!(p.audio_codec(), Some(&Codec::Opus), "{p:?}");
        }
        // (Matroska times in whole milliseconds; Opus's pre-skip, see tests/export/formats.rs)
        assert!((p.duration_ms() - 1_000).abs() < 150, "{p:?}");
    }

    // AV1 in MP4 (where DNxHR was), and FFV1 with FLAC in MKV
    if lightair_svtav1::AVAILABLE {
        let p = probed(&export("av1", quiet(preset("AV1")), (0, 1_000)));
        assert_eq!((p.video_codec(), p.size()), (Some(&Codec::Av1), (640, 360)), "{p:?}");
        if PLATFORM_SOUND {
            assert_eq!(p.audio_codec(), Some(&Codec::Aac), "{p:?}");
        }
    }
    let p = probed(&export("archive", preset("Archive (lossless)"), (0, 1_000)));
    assert_eq!((p.video_codec(), p.audio_codec()), (Some(&Codec::Ffv1), Some(&Codec::Flac)), "{p:?}");

    // a GIF: no sound, at most 960 wide
    let gif = export("anim", ExportSettings { size: Some((1920, 1080)), ..preset("GIF") }, (0, 1_000));
    assert_eq!(gif.extension().and_then(|e| e.to_str()), Some("gif"));
    let first = lightair_media::still::still_frames(&gif).unwrap().next().expect("a frame").unwrap();
    assert_eq!((first.image.width, first.image.height), (960, 540));

    // the sound alone: WAV, and settings saved for MP3 (no longer made), which make an M4A
    let p = probed(&export("sound", preset("Audio (WAV)"), all));
    let s24 = Codec::Pcm(PcmFormat { bits: 24, float: false, big_endian: false, signed: true });
    assert_eq!((p.video_codec(), p.audio_codec()), (None, Some(&s24)), "{p:?}");
    assert!((p.duration_ms() - 3_000).abs() < 150, "{p:?}");
    if PLATFORM_SOUND {
        let mp3 = export(
            "sound",
            ExportSettings { container: Container::Mp3, audio: Some(AudioCodec::Mp3), ..preset("Audio (WAV)") },
            (0, 1_500),
        );
        assert_eq!(mp3.extension().and_then(|e| e.to_str()), Some("m4a"), "{}", mp3.display());
        let p = probed(&mp3);
        assert_eq!((p.video_codec(), p.audio_codec()), (None, Some(&Codec::Aac)), "{p:?}");
        assert!((p.duration_ms() - 1_500).abs() < 150, "{p:?}");
    }

    // PNG frames: a folder of them, one a frame
    let frames = export("frames", preset("PNG frames"), (0, 500));
    assert!(frames.is_dir());
    let n = std::fs::read_dir(&frames)
        .unwrap()
        .filter(|e| e.as_ref().is_ok_and(|e| e.path().extension().is_some_and(|x| x == "png")))
        .count();
    assert!((14..=16).contains(&n), "{n} frames for half a second at 30");
}

/// A PNG's pixels, RGBA.
fn png_rgba(path: &Path) -> Vec<u8> {
    lightair_media::still::read_still(path).unwrap().rgba().to_vec()
}

#[test]
fn transparent_exports_keep_the_background_see_through() {
    let dir = tempfile::tempdir().unwrap();
    crate::sound_cache();
    let Some(red) = solid(dir.path(), "red.mp4", (640, 360), RED, 1) else { return };
    // a small red picture in the middle: around it, nothing
    let mut seq_project = Project::new("", (640, 360), 30);
    let mut seq = seq_project.first_mut();
    let r = seq.add_media(Media::from_file(&red).unwrap());
    let c = seq.append(r).unwrap();
    seq.clip_mut(c).unwrap().transform = Transform { scale: 0.4, ..Transform::default() };
    let mut renderer = match SequenceRenderer::new(seq.view()) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("no renderer here ({e}); skipping");
            return;
        }
    };
    let range = (0, 500);
    // PNG frames: the corner clear, the middle solid red
    let png = preset("PNG frames");
    let frames = renderer
        .export_with(&dir.path().join("frames"), &ExportSettings { alpha: true, ..png }, range, |_| true)
        .unwrap();
    let raw = png_rgba(&frames.join("frames_00000.png"));
    assert_eq!(raw.len(), 640 * 360 * 4);
    let px = |x: usize, y: usize| {
        let i = (y * 640 + x) * 4;
        [raw[i], raw[i + 1], raw[i + 2], raw[i + 3]]
    };
    assert_eq!(px(5, 5)[3], 0, "the corner is see-through");
    let mid = px(320, 180);
    assert!(mid[3] > 250 && mid[0] > 200 && mid[2] < 60, "the middle is solid red: {mid:?}");
    // the same project, not transparent: a black corner, opaque
    let flat = renderer.export_with(&dir.path().join("flat"), &png, range, |_| true).unwrap();
    let raw2 = png_rgba(&flat.join("flat_00000.png"));
    assert_eq!(&raw2[..4], &[0, 0, 0, 255], "without transparency, black");

    // the video formats that carry it: the track says alpha (what the pictures hold is
    // tests/export/formats.rs's)
    let alpha = |path: &Path| track(&*open(path), TrackKind::Video).unwrap().video.unwrap();
    if cfg!(target_os = "macos") {
        let prores =
            renderer.export_with(&dir.path().join("prores"), &preset("ProRes 4444 (transparent)"), range, |_| true);
        let v = alpha(&prores.unwrap());
        assert!(v.alpha && v.chroma_shift == (0, 0), "ProRes 4444 with alpha: {v:?}");
        let hevc = renderer.export_with(&dir.path().join("hevc"), &preset("HEVC (transparent)"), range, |_| true);
        let hevc = hevc.unwrap();
        assert_eq!(track(&*open(&hevc), TrackKind::Video).unwrap().codec, Codec::Hevc);
        assert!(alpha(&hevc).alpha, "HEVC keeps its alpha");
    }
    if lightair_vpx::AVAILABLE {
        let webm = renderer.export_with(&dir.path().join("web"), &preset("WebM (transparent)"), range, |_| true);
        assert!(alpha(&webm.unwrap()).alpha, "WebM keeps its alpha");
    }
}
