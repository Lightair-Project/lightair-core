//! A dubbed medium's languages in the mix: the canvas plays the language it's set to, and a
//! trimmed clip plays its own stretch of the dub, so a language follows the edit.

use lightair_render::dub::{Dub, Dubs, words_of};
use lightair_render::mix::Mix;
use lightair_render::sequence::TrackKind;

use crate::{clip_on_new_track, left, medium, project};

const RATE: u32 = 1_000;

#[test]
fn a_trimmed_clip_plays_its_own_stretch_of_the_language_the_canvas_plays() {
    let dir = tempfile::tempdir().unwrap();
    // the Spanish dub: 0.6 for its first two seconds, 0.9 for the next two
    let spanish = dir.path().join("es.wav");
    let dub: Vec<f32> = (0..4 * RATE).flat_map(|i| if i < 2 * RATE { [0.6, 0.6] } else { [0.9, 0.9] }).collect();
    lightair_render::sound::write_wav(&spanish, &dub, RATE).unwrap();

    let mut p = project();
    let mut s = p.first_mut();
    let speech = medium(&mut s, "/dub/0.2.dc");
    let m = s.media.iter_mut().find(|m| m.id == speech).unwrap();
    let words = words_of(m);
    let mut d = Dubs::default();
    d.languages.insert("es".into(), Dub { file: spanish, words });
    Dubs::set(m, d);
    // the clip starts two seconds into the medium
    clip_on_new_track(&mut s, TrackKind::Audio, speech, 0, |c| c.in_ms = 2_000);

    let original = Mix::new(s.view(), RATE).unwrap().unwrap().render(0, RATE as usize);
    assert!((left(&original, RATE, 500) - 0.2).abs() < 1e-3, "the original: {}", left(&original, RATE, 500));
    s.language = Some("es".into());
    let dubbed = Mix::new(s.view(), RATE).unwrap().unwrap().render(0, RATE as usize);
    assert!(
        (left(&dubbed, RATE, 500) - 0.9).abs() < 1e-3,
        "Spanish, from two seconds in: {}",
        left(&dubbed, RATE, 500)
    );
}
