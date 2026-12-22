//! A sound clip's volume as an envelope: a segment between two volume keys plays along its bend,
//! and cutting a clip inside a bent segment leaves the sound as it was.

use lightair_render::mix::Mix;
use lightair_render::sequence::{TrackKind, VolumeKey};

use crate::{clip_on_new_track, left, medium, project};

const RATE: u32 = 1_000;

/// What a constant full-level clip plays at `ms` with its volume going from 1 to 0 over its first
/// two seconds along `bend`.
fn falling(bend: f32, ms: u64) -> f32 {
    let mut p = project();
    let mut s = p.first_mut();
    let a = medium(&mut s, "/envelope/1.0.dc");
    clip_on_new_track(&mut s, TrackKind::Audio, a, 0, |c| {
        c.volume_keys =
            vec![VolumeKey { at_ms: 0, volume: 1.0, bend }, VolumeKey { at_ms: 2_000, volume: 0.0, bend: 0.0 }];
    });
    let mix = Mix::new(s.view(), RATE).unwrap().unwrap().render(0, 4 * RATE as usize);
    left(&mix, RATE, ms)
}

#[test]
fn a_bent_volume_segment_plays_along_its_bend() {
    // halfway through the fall: straight is half; bent up it holds near the start; bent down it
    // has nearly arrived
    let (straight, held, rushed) = (falling(0.0, 1_000), falling(1.0, 1_000), falling(-1.0, 1_000));
    assert!((straight - 0.5).abs() < 0.01, "straight: {straight}");
    assert!(held > 0.9, "bent up: {held}");
    assert!(rushed < 0.2, "bent down: {rushed}");
    // either way it starts and ends at its keys
    assert!((falling(1.0, 0) - 1.0).abs() < 0.01 && falling(-1.0, 2_500).abs() < 0.01);
}

#[test]
fn cutting_a_clip_inside_a_bent_segment_keeps_its_sound() {
    let mut p = project();
    let mut s = p.first_mut();
    let a = medium(&mut s, "/envelope/1.0.dc");
    let clip = clip_on_new_track(&mut s, TrackKind::Audio, a, 0, |c| {
        c.volume_keys =
            vec![VolumeKey { at_ms: 0, volume: 1.0, bend: 0.7 }, VolumeKey { at_ms: 2_000, volume: 0.1, bend: 0.0 }];
    });
    let before = Mix::new(s.view(), RATE).unwrap().unwrap().render(0, 4 * RATE as usize);
    assert!(s.split(clip, 700).is_some());
    let after = Mix::new(s.view(), RATE).unwrap().unwrap().render(0, 4 * RATE as usize);
    let worst =
        (0..4_000).step_by(10).map(|ms| (left(&before, RATE, ms) - left(&after, RATE, ms)).abs()).fold(0f32, f32::max);
    assert!(worst < 0.03, "{worst} apart");
}
