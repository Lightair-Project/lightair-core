//! Transitions on a cut (lightair-docs plans/transitions.md): what the sound does across one
//! (cross-fade, J and L cuts, a whoosh), where one sits over its cut, and what its picture shows
//! (a luma matte, a film dissolve, Move carrying a clip across the cut). Sound tests read the
//! Rust mix; picture tests skip themselves without a GPU.

use lightair_model::Id;
use lightair_render::mix::Mix;
use lightair_render::sequence::{
    Clip, SeqMut, Track, TrackKind, Transition, TransitionAlign, TransitionKind, TransitionSound,
};
use lightair_render::transitions::{Luma, LumaOf};

use crate::{left, medium, near, project, px, renderer};

const RATE: u32 = 1_000;

/// A cut at 2 s on a new picture track: `a` from 0 to 2 s, then `b` (from `b_in` ms into its
/// file) to 4 s, arriving through `tn`. The two clips' ids.
fn cut(s: &mut SeqMut, a: &str, b: &str, b_in: u64, tn: Transition) -> (Id, Id) {
    let (ma, mb) = (medium(s, a), medium(s, b));
    let first = Clip::new(ma, 0, 2_000);
    let mut second = Clip::new(mb, 2_000, 2_000);
    second.in_ms = b_in;
    second.out_ms = b_in + 2_000;
    second.transition = Some(tn);
    let ids = (first.id, second.id);
    s.tracks.insert(0, Track { clips: vec![first, second], ..Track::empty(TrackKind::Video) });
    ids
}

fn with_sound(kind: TransitionKind, ms: u64, sound: TransitionSound) -> Transition {
    Transition { sound, ..Transition::new(kind, ms) }
}

/// The mix's left channel over 0..4 s at [`RATE`].
fn heard(s: &SeqMut) -> Vec<f32> {
    Mix::new(s.view(), RATE).unwrap().unwrap().render(0, 4 * RATE as usize)
}

// ------------------------------------------------------------ sound

#[test]
fn a_transition_saved_before_sound_cross_fades_came_in_still_cuts_its_sound() {
    let mut p = project();
    let mut s = p.first_mut();
    // as a project from before wrote it: no sound settings
    let old: Transition = serde_json::from_str(r#"{"kind":"crossfade","duration_ms":1000}"#).unwrap();
    cut(&mut s, "/old/0.6.dc", "/old/0.2.dc", 1_000, old);
    let mix = heard(&s);
    assert!((left(&mix, RATE, 1_900) - 0.6).abs() < 1e-3, "before the cut: {}", left(&mix, RATE, 1_900));
    assert!((left(&mix, RATE, 2_100) - 0.2).abs() < 1e-3, "after it: {}", left(&mix, RATE, 2_100));
}

#[test]
fn a_new_transitions_sound_cross_fade_is_kept_when_the_project_is_saved() {
    let mut p = project();
    let mut s = p.first_mut();
    let saved = serde_json::to_string(&Transition::new(TransitionKind::Crossfade, 1_000)).unwrap();
    let read: Transition = serde_json::from_str(&saved).unwrap();
    cut(&mut s, "/new/0.6.dc", "/new/0.2.dc", 1_000, read);
    let mix = heard(&s);
    // past the cut the sound before it still plays, fading out under the one after
    let after = left(&mix, RATE, 2_100);
    assert!(after > 0.3 && after < 0.6, "both heard past the cut: {after}");
    assert!((left(&mix, RATE, 2_600) - 0.2).abs() < 1e-3, "after the transition: {}", left(&mix, RATE, 2_600));
}

#[test]
fn a_sound_cross_fade_holds_its_loudness_through_the_transition() {
    const R: u32 = 8_000;
    let mut p = project();
    let mut s = p.first_mut();
    // two different tones, as two sounds that don't move together
    cut(&mut s, "/xf/0.5@440.sine", "/xf/0.5@880.sine", 1_000, Transition::new(TransitionKind::Crossfade, 1_000));
    let mix = Mix::new(s.view(), R).unwrap().unwrap().render(0, 4 * R as usize);
    let rms_db = |from: u64, to: u64| {
        let (a, b) = ((from * R as u64 / 1000) as usize, (to * R as u64 / 1000) as usize);
        let sq: f32 = (a..b).map(|i| mix[i * 2] * mix[i * 2]).sum::<f32>() / (b - a) as f32;
        10.0 * sq.max(1e-12).log10()
    };
    let (before, middle, after) = (rms_db(1_200, 1_400), rms_db(1_900, 2_100), rms_db(2_600, 2_800));
    assert!((middle - before).abs() < 1.0 && (middle - after).abs() < 1.0, "{before:.1} {middle:.1} {after:.1} dB");
}

#[test]
fn a_j_cut_brings_the_next_sound_in_early() {
    let mut p = project();
    let mut s = p.first_mut();
    let j = TransitionSound { crossfade: false, offset_ms: -400, whoosh: None };
    cut(&mut s, "/j/0.6.dc", "/j/0.2.dc", 1_000, with_sound(TransitionKind::Crossfade, 500, j));
    let mix = heard(&s);
    assert!((left(&mix, RATE, 1_500) - 0.6).abs() < 1e-3, "{}", left(&mix, RATE, 1_500));
    assert!((left(&mix, RATE, 1_700) - 0.2).abs() < 1e-3, "the next sound from 1.6 s: {}", left(&mix, RATE, 1_700));
}

#[test]
fn a_j_cut_leads_no_further_than_the_next_clips_file_reaches_back() {
    let mut p = project();
    let mut s = p.first_mut();
    // only 200 ms of the next file before its in point
    let j = TransitionSound { crossfade: false, offset_ms: -400, whoosh: None };
    cut(&mut s, "/jl/0.6.dc", "/jl/0.2.dc", 200, with_sound(TransitionKind::Crossfade, 500, j));
    let mix = heard(&s);
    assert!((left(&mix, RATE, 1_700) - 0.6).abs() < 1e-3, "no gap before it: {}", left(&mix, RATE, 1_700));
    assert!((left(&mix, RATE, 1_850) - 0.2).abs() < 1e-3, "it leads by 200 ms: {}", left(&mix, RATE, 1_850));
}

#[test]
fn an_l_cut_lets_the_sound_before_run_on() {
    let mut p = project();
    let mut s = p.first_mut();
    let l = TransitionSound { crossfade: false, offset_ms: 400, whoosh: None };
    cut(&mut s, "/l/0.6.dc", "/l/0.2.dc", 1_000, with_sound(TransitionKind::Crossfade, 500, l));
    let mix = heard(&s);
    // past the cut the sound before it carries on until 2.4 s, then the next one's comes in
    assert!((left(&mix, RATE, 2_200) - 0.6).abs() < 1e-3, "the one before at 2.2 s: {}", left(&mix, RATE, 2_200));
    assert!((left(&mix, RATE, 2_500) - 0.2).abs() < 1e-3, "the next from 2.4 s: {}", left(&mix, RATE, 2_500));
}

#[test]
fn a_transitions_whoosh_plays_centred_on_its_cut() {
    let mut p = project();
    let mut s = p.first_mut();
    // a 400 ms whoosh, over a cut between two silences
    let file = std::path::PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("transition-whoosh.wav");
    lightair_render::sound::write_wav(&file, &vec![0.3; 48_000 * 2 * 4 / 10], 48_000).unwrap();
    let whoosh = medium(&mut s, file.to_str().unwrap());
    let sound = TransitionSound { crossfade: false, offset_ms: 0, whoosh: Some(whoosh) };
    cut(&mut s, "/w/0.dc", "/w/0.dc", 1_000, with_sound(TransitionKind::Crossfade, 400, sound));
    let mix = heard(&s);
    assert!((left(&mix, RATE, 2_000) - 0.3).abs() < 1e-2, "at the cut: {}", left(&mix, RATE, 2_000));
    assert!(left(&mix, RATE, 1_700).abs() < 1e-3 && left(&mix, RATE, 2_300).abs() < 1e-3, "only around it");
}

// ------------------------------------------------------------ the reveal

#[test]
fn a_brightness_reveal_shows_the_brightest_first_and_all_of_it_by_the_end() {
    let reveal = |at, bright_first| Luma { of: LumaOf::Own, at, soft: 0.1, bright_first };
    for y in [0.0, 0.5, 1.0] {
        assert_eq!(reveal(0.0, true).alpha(y), 0.0, "nothing at the start ({y})");
        assert_eq!(reveal(1.0, true).alpha(y), 1.0, "all of it at the end ({y})");
    }
    let half = reveal(0.5, true);
    assert!(half.alpha(1.0) == 1.0 && half.alpha(0.0) == 0.0, "white first, black last");
    let dark = reveal(0.5, false);
    assert!(dark.alpha(0.0) == 1.0 && dark.alpha(1.0) == 0.0, "or the darkest first");
}

#[test]
fn a_softer_reveal_has_a_wider_edge() {
    let edge = |soft| {
        let r = Luma { of: LumaOf::Own, at: 0.5, soft, bright_first: true };
        (0..=100).map(|i| r.alpha(i as f32 / 100.0)).filter(|a| *a > 0.0 && *a < 1.0).count()
    };
    assert!(edge(0.4) > 3 * edge(0.05), "{} vs {}", edge(0.4), edge(0.05));
}

// ------------------------------------------------------------ the picture

fn frame_at(s: &SeqMut, ms: u64) -> Option<Vec<u8>> {
    Some(renderer(s.view())?.frame(ms))
}

/// `ff0000` red and `0000ff` blue as a frame holds them (RGBA).
const RED: [i32; 3] = [255, 0, 0];
const BLUE: [i32; 3] = [0, 0, 255];

fn neither(c: [i32; 3]) -> bool {
    !near(c, RED, 40) && !near(c, BLUE, 40)
}

#[test]
fn a_transition_ending_at_its_cut_plays_before_it() {
    let mut p = project();
    let mut s = p.first_mut();
    let tn = Transition { align: TransitionAlign::Before, ..Transition::new(TransitionKind::Crossfade, 1_000) };
    cut(&mut s, "/before/ff0000.solid", "/before/0000ff.solid", 1_000, tn);
    let Some(during) = frame_at(&s, 1_500) else { return };
    let after = frame_at(&s, 2_250).unwrap();
    assert!(neither(px(&during, 320, 160, 90)), "mixing at 1.5 s: {:?}", px(&during, 320, 160, 90));
    assert!(
        near(px(&after, 320, 160, 90), BLUE, 8),
        "the next clip alone after the cut: {:?}",
        px(&after, 320, 160, 90)
    );
}

#[test]
fn a_transition_starting_at_its_cut_plays_after_it() {
    let mut p = project();
    let mut s = p.first_mut();
    let tn = Transition { align: TransitionAlign::After, ..Transition::new(TransitionKind::Crossfade, 1_000) };
    cut(&mut s, "/after/ff0000.solid", "/after/0000ff.solid", 1_000, tn);
    let Some(before) = frame_at(&s, 1_750) else { return };
    let during = frame_at(&s, 2_500).unwrap();
    assert!(near(px(&before, 320, 160, 90), RED, 8), "the clip before alone: {:?}", px(&before, 320, 160, 90));
    assert!(neither(px(&during, 320, 160, 90)), "mixing at 2.5 s: {:?}", px(&during, 320, 160, 90));
}

#[test]
fn a_luma_matte_reveals_the_next_clip_where_its_picture_is_white_first() {
    let mut p = project();
    let mut s = p.first_mut();
    // the matte: black on the left half, white on the right
    let matte = medium(&mut s, "/matte/blackwhite.key");
    let tn = Transition { source: Some(matte), ..Transition::new(TransitionKind::LumaMatte, 1_000) };
    cut(&mut s, "/matte/ff0000.solid", "/matte/0000ff.solid", 1_000, tn);
    let Some(f) = frame_at(&s, 2_000) else { return };
    assert!(near(px(&f, 320, 260, 90), BLUE, 24), "the white half already through: {:?}", px(&f, 320, 260, 90));
    assert!(near(px(&f, 320, 60, 90), RED, 24), "the black half not yet: {:?}", px(&f, 320, 60, 90));
}

#[test]
fn a_film_dissolve_mixes_in_light_so_its_middle_is_brighter_than_a_crossfades() {
    let middle = |kind| {
        let mut p = project();
        let mut s = p.first_mut();
        cut(&mut s, "/film/ffffff.solid", "/film/000000.solid", 1_000, Transition::new(kind, 1_000));
        Some(px(&frame_at(&s, 2_000)?, 320, 160, 90)[1])
    };
    let Some(film) = middle(TransitionKind::FilmDissolve) else { return };
    let plain = middle(TransitionKind::Crossfade).unwrap();
    // white to black, half way: linear light is about 188 of 255, a plain mix about 128
    assert!((film - 188).abs() <= 12, "film dissolve: {film}");
    assert!(film > plain + 30, "film {film} against crossfade {plain}");
}

#[test]
fn move_carries_a_clip_that_continues_across_the_cut_to_its_new_place() {
    let mut p = project();
    let mut s = p.first_mut();
    cut(&mut s, "/move/000000.solid", "/move/000000.solid", 1_000, Transition::new(TransitionKind::Move, 1_000));
    // above it, the same red box ends at the cut on the left and carries on from it on the right
    let red = medium(&mut s, "/move/ff0000.solid");
    let place = |c: &mut Clip, x: f32| {
        c.transform.x = x;
        c.transform.scale = 0.25;
    };
    let mut left_box = Clip::new(red, 0, 2_000);
    place(&mut left_box, -100.0);
    let mut right_box = Clip::new(red, 2_000, 2_000);
    right_box.in_ms = 1_000;
    right_box.out_ms = 3_000;
    place(&mut right_box, 100.0);
    s.tracks.insert(0, Track { clips: vec![left_box, right_box], ..Track::empty(TrackKind::Video) });
    let Some(f) = frame_at(&s, 2_000) else { return };
    assert!(near(px(&f, 320, 160, 90), RED, 40), "half way between its places: {:?}", px(&f, 320, 160, 90));
    assert!(!near(px(&f, 320, 60, 90), RED, 60), "not still where it was: {:?}", px(&f, 320, 60, 90));
    assert!(!near(px(&f, 320, 260, 90), RED, 60), "nor already where it goes: {:?}", px(&f, 320, 260, 90));
}
