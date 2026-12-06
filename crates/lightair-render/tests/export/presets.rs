//! The export panel's ready-made settings and settings saved in older projects (DNxHR and MP3
//! exports are no longer made: settings saved for them make the nearest format that is).

use lightair_render::exporter::{AudioCodec, Container, ExportSettings, PRESETS, VideoCodec};

fn preset(name: &str) -> ExportSettings {
    PRESETS.iter().find(|(n, _, _)| *n == name).unwrap_or_else(|| panic!("a preset called {name}")).2
}

#[test]
fn no_preset_makes_dnxhr_or_mp3_and_every_one_fits_its_container() {
    for (name, _, s) in PRESETS {
        assert!(s.video != VideoCodec::DnxHr || !s.container.has_video(), "{name}");
        assert!(s.container != Container::Mp3 && s.audio != Some(AudioCodec::Mp3), "{name}");
        if s.alpha && !s.alpha_possible() {
            // transparency this platform's encoder can't make (HEVC alpha off macOS): the preset
            // loses its alpha and nothing else
            assert_eq!(s.fixed(), ExportSettings { alpha: false, ..*s }, "{name}: only its alpha goes");
        } else {
            assert_eq!(s.fixed(), *s, "{name}: its codecs belong in its container");
        }
    }
    assert!(!Container::ALL.contains(&Container::Mp3), "MP3 isn't offered as a container");
}

#[test]
fn settings_saved_with_dnxhr_or_mp3_open_as_what_replaced_them() {
    // as a project file has them: DNxHR HQX in MOV and in MKV, MP3 sound alone and in a video
    let saved = |s: ExportSettings| -> ExportSettings {
        let json = serde_json::to_string(&s).unwrap();
        serde_json::from_str(&json).expect("old settings still load")
    };
    let base = preset("Standard");
    let dnx = saved(ExportSettings { container: Container::Mov, video: VideoCodec::DnxHr, profile: 3, ..base });
    assert_eq!((dnx.container, dnx.video, dnx.profile, dnx.ten_bit), (Container::Mov, VideoCodec::ProRes, 3, true));
    let dnx_mkv = saved(ExportSettings { container: Container::Mkv, video: VideoCodec::DnxHr, ..base });
    assert_eq!((dnx_mkv.container, dnx_mkv.video), (Container::Mkv, VideoCodec::ProRes), "an MKV stays an MKV");
    let mp3 = saved(ExportSettings { container: Container::Mp3, audio: Some(AudioCodec::Mp3), ..preset("Podcast") });
    assert_eq!((mp3.container, mp3.audio), (Container::M4a, Some(AudioCodec::Aac)));
    let mp3_in_mkv = saved(ExportSettings { container: Container::Mkv, audio: Some(AudioCodec::Mp3), ..base });
    assert_eq!((mp3_in_mkv.container, mp3_in_mkv.audio), (Container::Mkv, Some(AudioCodec::Aac)));
    // what an export of them writes
    assert_eq!(mp3.target(std::path::Path::new("talk.mp3")), std::path::Path::new("talk.m4a"));
}

#[test]
fn prores_is_offered_everywhere_but_windows() {
    for name in ["ProRes 422 HQ", "ProRes 4444 (transparent)"] {
        assert_eq!(preset(name).available(), !cfg!(windows), "{name}");
    }
    for name in ["Standard", "AV1", "Web (WebM)", "Archive (lossless)", "GIF", "Audio (FLAC)", "Podcast"] {
        assert!(preset(name).available(), "{name}");
    }
    // a sound-only export doesn't care which video codec it carries
    let flac = ExportSettings { video: VideoCodec::ProRes, ..preset("Audio (FLAC)") };
    assert!(flac.available());
}
