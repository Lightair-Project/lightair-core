//! A video track over what's below it: its opacity times its clips', its blend mode for the clips
//! that lay themselves over, and its solo showing its pictures alone without silencing the sound.

use lightair_render::mix::Mix;
use lightair_render::sequence::{BlendMode, Project, TrackKind};

use crate::{clip_on_new_track, left, medium, near, project, px, renderer};

const W: u32 = 320;

/// `over` on a track above `under`, the clip and its track edited; the middle pixel at 1 s.
fn middle(under: &str, over: &str, edit: impl FnOnce(&mut Project)) -> Option<[i32; 3]> {
    let mut p = project();
    let mut s = p.first_mut();
    let (a, b) = (medium(&mut s, under), medium(&mut s, over));
    clip_on_new_track(&mut s, TrackKind::Video, a, 0, |_| {});
    clip_on_new_track(&mut s, TrackKind::Video, b, 0, |_| {});
    edit(&mut p);
    Some(px(&renderer(p.first())?.frame(1_000), W, 160, 90))
}

/// The top track (the one put in last).
fn top(p: &mut Project) -> &mut lightair_render::sequence::Track {
    &mut p.canvases[0].sequence.tracks[0]
}

#[test]
fn a_tracks_opacity_multiplies_its_clips_own() {
    // white over black at half the clip's opacity on a half-opaque track…
    let Some(both) = middle("/m/000000.solid", "/m/ffffff.solid", |p| {
        top(p).opacity = Some(0.5);
        top(p).clips[0].transform.opacity = 0.5;
    }) else {
        return;
    };
    // …is the clip at a quarter on a track as it is
    let quarter = middle("/m/000000.solid", "/m/ffffff.solid", |p| top(p).clips[0].transform.opacity = 0.25).unwrap();
    let half = middle("/m/000000.solid", "/m/ffffff.solid", |p| top(p).clips[0].transform.opacity = 0.5).unwrap();
    assert!(near(both, quarter, 4), "half of a half: {both:?}, a quarter: {quarter:?}");
    assert!(both[0] < half[0] - 20, "the track's opacity counts: {both:?} vs {half:?}");
}

#[test]
fn a_tracks_blend_mode_applies_to_its_clips_that_lay_themselves_over() {
    // mid-grey over orange, the track multiplying
    let Some(normal_clip) = middle("/m/ff8000.solid", "/m/808080.solid", |p| top(p).blend = BlendMode::Multiply) else {
        return;
    };
    assert!(near(normal_clip, [128, 64, 0], 6), "multiplied by its track: {normal_clip:?}");
    // a clip with a blend of its own keeps it
    let own = middle("/m/ff8000.solid", "/m/808080.solid", |p| {
        top(p).blend = BlendMode::Multiply;
        top(p).clips[0].blend = BlendMode::Screen;
    })
    .unwrap();
    assert!(near(own, [255, 192, 128], 6), "screened, its own: {own:?}");
}

#[test]
fn a_soloed_video_track_shows_its_pictures_alone_and_the_sound_still_plays() {
    const RATE: u32 = 1_000;
    let mut p = project();
    let mut s = p.first_mut();
    let (blue, red, voice) =
        (medium(&mut s, "/m/0000ff.solid"), medium(&mut s, "/m/ff0000.solid"), medium(&mut s, "/vsolo/0.4.dc"));
    clip_on_new_track(&mut s, TrackKind::Video, blue, 0, |_| {});
    clip_on_new_track(&mut s, TrackKind::Video, red, 0, |c| c.transform.scale = 0.5);
    clip_on_new_track(&mut s, TrackKind::Audio, voice, 0, |_| {});
    // the blue one below soloed: the red one in front of it isn't drawn
    s.tracks[1].solo = true;
    let mix = Mix::new(s.view(), RATE).unwrap().expect("the sound track's sound");
    let level = left(&mix.render(0, 2 * RATE as usize), RATE, 1_000);
    assert!((level - 0.4).abs() < 1e-4, "the sound track still sounds: {level}");
    let Some(mut r) = renderer(p.first()) else { return };
    let f = r.frame(1_000);
    assert!(near(px(&f, W, 160, 90), [0, 0, 255], 8), "only the soloed picture: {:?}", px(&f, W, 160, 90));
}

#[test]
fn a_clip_shorter_than_the_shortest_trim_is_left_as_it_is_when_trimmed_shorter() {
    let mut p = crate::project();
    let mut s = p.first_mut();
    let red = crate::medium(&mut s, "/m/ff0000.solid");
    let clip = crate::clip_on_new_track(&mut s, TrackKind::Video, red, 1_000, |c| c.out_ms = 50);
    s.place(red, 1_050, Some(0)).unwrap();
    s.trim_end(clip, 1_010);
    s.trim_start(clip, 1_040);
    let c = s.clip(clip).unwrap();
    assert_eq!((c.start_ms, c.end_ms(), c.in_ms), (1_000, 1_050, 0));
}
