//! A take camera's background in the Editor: found as Live found it (its study made Live's way,
//! at the effect's quality) unless Refine edges is on, which needs a study of its own.

use lightair_render::cam_background::Look;
use lightair_render::matte::{self, Mode};
use lightair_render::sequence::{CamBackground, Clip, TrackKind};

use crate::{clip_on_new_track, medium, project};

#[test]
fn refine_edges_off_uses_the_study_made_as_live_finds_the_person_and_on_needs_its_own() {
    let mut p = project();
    let mut s = p.first_mut();
    let m = medium(&mut s, "/matte/808080.solid");
    let id = clip_on_new_track(&mut s, TrackKind::Video, m, 0, |_| {});
    let media = s.media(m).unwrap().clone();
    let clip_with = |look: Look| Clip {
        background: Some(CamBackground { look, analysed: Some((0, media.duration_ms)) }),
        ..s.clip(id).unwrap().clone()
    };
    // a blur at Live's balanced quality, studied as Live finds the person
    let live = Look { mode: 1, quality: 1, ..Look::default() };
    let file = matte::file_for(&media, (0, media.duration_ms), Mode::Live(1));
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, b"").unwrap();
    assert!(matte::studied(&clip_with(live.clone()), &media), "Refine edges off: Live's study");
    assert!(!matte::studied(&clip_with(Look { refine: true, ..live.clone() }), &media), "on: a study of its own");
    assert!(!matte::studied(&clip_with(Look { quality: 2, ..live }), &media), "another quality: its own");
}
