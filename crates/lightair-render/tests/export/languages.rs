//! A dubbed canvas exported with a sound track for each language: the file's own sound first,
//! then each language, each tagged with its language so players offer them by name.

use std::path::Path;

use lightair_media::TrackKind;
use lightair_render::dub::{Dub, Dubs, words_of};
use lightair_render::exporter::{ExportSettings, PRESETS};
use lightair_render::sequence::{Media, Project};

use crate::support::{self, numbered_clip, open, renderer};

fn tone(dir: &Path, name: &str, level: f32) -> std::path::PathBuf {
    let path = dir.join(name);
    let s: Vec<f32> =
        (0..48_000).flat_map(|n| [level * (n as f32 * 440.0 * std::f32::consts::TAU / 48_000.0).sin(); 2]).collect();
    lightair_render::sound::write_wav(&path, &s, 48_000).unwrap();
    path
}

#[test]
fn each_language_is_a_sound_track_of_its_own_tagged_with_its_language() {
    let dir = tempfile::tempdir().unwrap();
    support::setup();
    let Some(clip) = numbered_clip(dir.path(), 30) else { return };
    let mut p = Project::new("", (128, 96), 30);
    let mut s = p.first_mut();
    let v = s.add_media(Media::from_file(&clip).unwrap());
    s.append(v).unwrap();
    let mut speech = Media::from_file(&tone(dir.path(), "speech.wav", 0.1)).unwrap();
    let words = words_of(&speech);
    let mut d = Dubs::default();
    d.languages.insert("es".into(), Dub { file: tone(dir.path(), "es.wav", 0.2), words });
    Dubs::set(&mut speech, d);
    let t = s.add_media(speech);
    s.place(t, 0, None).unwrap();
    let Some(mut r) = renderer(&p) else { return };
    lightair_render::sound::prepare(r.seq()).unwrap();

    let settings: ExportSettings =
        PRESETS.iter().find(|(n, _, _)| *n == "Archive (lossless)").expect("the archive preset").2;
    let out = dir.path().join("dubbed.mkv");
    let languages = Some((
        ("Original".to_string(), "und".to_string()),
        vec![(Some("es".to_string()), "Spanish".to_string(), "spa".to_string())],
    ));
    lightair_render::export_sink::export_languages(&mut r, &out, &settings, (0, 1_000), languages, &mut |_| true)
        .unwrap_or_else(|f| panic!("{}", f.error));

    let file = open(&settings.migrated().target(&out));
    let sound: Vec<Option<String>> =
        file.tracks().iter().filter(|t| t.kind == TrackKind::Audio).map(|t| t.language.clone()).collect();
    assert_eq!(sound, [Some("und".to_string()), Some("spa".to_string())], "the original, then Spanish");
}
