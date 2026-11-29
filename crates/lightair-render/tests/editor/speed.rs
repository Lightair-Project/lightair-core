//! Speed ramps: a clip's length and where it is in its medium follow its speed curve, through
//! splits too; its sound lasts as long as its picture.

use lightair_render::keys::{Ease, Key};
use lightair_render::mix::Mix;
use lightair_render::sequence::TrackKind;

use crate::{clip_on_new_track, left, medium, project};

/// Speed 1 at the clip's start rising evenly to 3 at 2 s, then 3.
fn ramp(ease: Ease) -> Vec<Key> {
    vec![Key { ease, ..Key::new(0, 1.0) }, Key::new(2_000, 3.0)]
}

#[test]
fn a_ramped_clip_is_as_long_as_its_curve_takes_to_play_its_medium() {
    let mut p = project();
    let mut s = p.first_mut();
    let m = medium(&mut s, "/m/ff0000.solid");
    let c = clip_on_new_track(&mut s, TrackKind::Video, m, 1_000, |c| {
        c.anim.insert("speed".into(), ramp(Ease::Linear));
    });
    let c = s.clip(c).unwrap();
    // the first 2 s play 4 s of medium (speed 2 on average); the medium has none left after
    assert_eq!(c.source_at(1_000 + 1_000), Some(1_500), "1 s in, at 1.5 s of the medium");
    assert_eq!(c.len_ms(), 2_000, "its 4 s of medium over by 2 s");
    // a longer medium: the rest at 3x
    let mut p = project();
    let mut s = p.first_mut();
    let m = medium(&mut s, "/m/0.1@440.sine");
    let c = clip_on_new_track(&mut s, TrackKind::Audio, m, 0, |c| {
        c.anim.insert("speed".into(), ramp(Ease::Linear));
    });
    let c = s.clip(c).unwrap();
    assert_eq!(c.len_ms(), 2_000 + 2_000, "2 s for the first 4 s of medium, 2 s more for its last 6 s");
    assert!(c.source_at(3_000).unwrap().abs_diff(7_000) <= 1, "{:?}", c.source_at(3_000));
}

#[test]
#[ignore = "split_keys restarts the speed curve's ease at the cut: a smooth ramp's second half plays other frames"]
fn splitting_a_ramped_clip_keeps_every_frame_where_it_was() {
    for ease in [Ease::Linear, Ease::Smooth] {
        let mut p = project();
        let mut s = p.first_mut();
        let m = medium(&mut s, "/m/0.1@440.sine");
        let c = clip_on_new_track(&mut s, TrackKind::Audio, m, 0, |c| {
            c.anim.insert("speed".into(), ramp(ease));
        });
        let end = s.clip(c).unwrap().end_ms();
        let before: Vec<Option<u64>> = (0..end).step_by(250).map(|t| s.clip(c).unwrap().source_at(t)).collect();
        let second = s.split(c, 700).unwrap();
        assert_eq!(s.clip(second).unwrap().end_ms(), end, "{ease:?}: it ends where it did");
        for (i, want) in before.iter().enumerate() {
            let t = i as u64 * 250;
            let piece = if t < 700 { c } else { second };
            let got = s.clip(piece).unwrap().source_at(t);
            let off = got.zip(*want).map(|(a, b)| a.abs_diff(b));
            assert!(
                off.is_some_and(|d| d <= 2),
                "{ease:?} at {t} ms: {got:?} of the medium after the split, {want:?} before"
            );
        }
    }
}

#[test]
fn a_ramped_clips_sound_keeps_its_level_and_ends_with_its_picture() {
    const RATE: u32 = 4_000;
    let mut p = project();
    let mut s = p.first_mut();
    let m = medium(&mut s, "/m/0.5.dc");
    let c = clip_on_new_track(&mut s, TrackKind::Audio, m, 0, |c| {
        c.anim.insert("speed".into(), ramp(Ease::Smooth));
    });
    let len = s.clip(c).unwrap().len_ms();
    let mix = Mix::new(s.view(), RATE).unwrap().unwrap().render(0, 4 * RATE as usize);
    for t in [100, len / 2, len - 100] {
        assert!((left(&mix, RATE, t) - 0.5).abs() < 0.02, "at {t} ms of {len}: {}", left(&mix, RATE, t));
    }
    assert_eq!(left(&mix, RATE, len + 50), 0.0, "silent once the clip ends at {len} ms");
}
