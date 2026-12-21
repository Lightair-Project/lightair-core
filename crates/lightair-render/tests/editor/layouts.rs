//! The layouts track with several cameras: who's talking worked out as cuts (a voice takes over
//! once it lasts, a cut holds), one camera in one place, and a layout of your own drawn (each
//! camera in its slot, the speaker's slot following the cuts, a picture in its box, a slot's
//! shadow under it).

use lightair_model::Id;
use lightair_render::edit::{CamLayout, CustomLayout, CustomSlot, Follow, LayoutKind, SlotShape, SlotShows};
use lightair_render::sequence::{Project, TakeRole, TrackKind};
use lightair_render::speaker::{STEP_MS, cuts_from_levels};

use crate::{clip_on_new_track, medium, near, project, px, renderer};

const W: u32 = 320;
const H: u32 = 180;

/// Each camera's level (dBFS) every step from 0 to `until_ms`: talking in its `spans` (from,
/// to, camera), silent otherwise.
fn levels(cameras: usize, spans: &[(u64, u64, usize)], until_ms: u64) -> Vec<Vec<f32>> {
    (0..until_ms / STEP_MS)
        .map(|i| {
            let t = i * STEP_MS;
            (0..cameras)
                .map(|c| if spans.iter().any(|s| s.2 == c && s.0 <= t && t < s.1) { -12.0 } else { -120.0 })
                .collect()
        })
        .collect()
}

#[test]
fn a_short_reply_doesnt_take_the_cut_and_a_voice_that_lasts_does() {
    // A talks, B answers for 0.3 s, A goes on, then B talks for two seconds
    let l = levels(2, &[(0, 2_000, 0), (2_000, 2_300, 1), (2_300, 4_000, 0), (4_000, 6_000, 1)], 6_000);
    assert_eq!(cuts_from_levels(&l, 0), [(0, 0), (4_000, 1)]);
}

#[test]
fn a_cut_holds_a_while_before_the_next() {
    // B starts talking a second after the stretch starts: it's on once the first cut has held
    let l = levels(2, &[(0, 1_000, 0), (1_000, 5_000, 1)], 5_000);
    let cuts = cuts_from_levels(&l, 10_000);
    assert_eq!(cuts.len(), 2, "{cuts:?}");
    assert_eq!(cuts[0], (10_000, 0));
    assert!(cuts[1].1 == 1 && cuts[1].0 > 11_000, "not before the first has held: {cuts:?}");
}

#[test]
fn one_camera_is_shown_in_one_place_only() {
    let mut l = CamLayout::new(0, 4_000, LayoutKind::Grid);
    // both places asked for camera B: the second gets the first one free
    l.cams = vec![1, 1];
    assert_eq!(l.assignment(0, 3, 2), [1, 0]);
    // following the speaker, the first place is theirs and the rest step aside
    l.follow = Some(Follow { mics: Vec::new(), cuts: vec![(0, 2)] });
    assert_eq!(l.assignment(1_000, 3, 2), [2, 1]);
}

/// A slot of `shows` at `rect` (fractions of the frame), square, no border, no shadow, covering.
fn slot(shows: SlotShows, rect: (f32, f32, f32, f32)) -> CustomSlot {
    CustomSlot { shows, rect, shape: SlotShape::Square, border: None, shadow: 0, fit: false }
}

/// A canvas of white under two cameras (A red, B blue, each on a track of its own), laid out by
/// one stretch of the layout of your own made of `slots`, edited by `edit`.
fn cameras_in(slots: Vec<CustomSlot>, edit: impl FnOnce(&mut CamLayout)) -> Project {
    let mut p = project();
    let mut s = p.first_mut();
    let (white, red, blue) =
        (medium(&mut s, "/m/ffffff.solid"), medium(&mut s, "/m/ff0000.solid"), medium(&mut s, "/m/0000ff.solid"));
    clip_on_new_track(&mut s, TrackKind::Video, white, 0, |_| {});
    // (the top track's camera is A)
    clip_on_new_track(&mut s, TrackKind::Video, blue, 0, |c| c.role = Some(TakeRole::Camera));
    clip_on_new_track(&mut s, TrackKind::Video, red, 0, |c| c.role = Some(TakeRole::Camera));
    let custom = CustomLayout { id: Id::new(), name: "Mine".into(), ratios: vec![("16:9".into(), slots)] };
    let mut l = CamLayout::new(0, 4_000, LayoutKind::Yours);
    l.move_ms = 0;
    l.custom = Some(custom.id);
    edit(&mut l);
    s.custom_layouts.push(custom);
    s.layouts.push(l);
    p
}

/// The colour at fractions (x, y) of the frame.
fn at(frame: &[u8], x: f32, y: f32) -> [i32; 3] {
    px(frame, W, (x * W as f32) as u32, (y * H as f32) as u32)
}

const LEFT: (f32, f32, f32, f32) = (0.05, 0.1, 0.4, 0.5);
const RIGHT: (f32, f32, f32, f32) = (0.55, 0.1, 0.4, 0.5);

#[test]
fn your_own_layout_puts_each_camera_in_its_slot_and_a_picture_in_its_box() {
    let p = cameras_in(
        vec![
            slot(SlotShows::Camera(1), LEFT),
            slot(SlotShows::Camera(0), RIGHT),
            slot(SlotShows::Picture("/slot/00ff00.solid".into()), (0.4, 0.7, 0.2, 0.25)),
        ],
        |_| {},
    );
    let Some(mut r) = renderer(p.first()) else { return };
    let f = r.frame(1_000);
    assert!(near(at(&f, 0.25, 0.35), [0, 0, 255], 8), "B on the left: {:?}", at(&f, 0.25, 0.35));
    assert!(near(at(&f, 0.75, 0.35), [255, 0, 0], 8), "A on the right: {:?}", at(&f, 0.75, 0.35));
    assert!(near(at(&f, 0.5, 0.82), [0, 255, 0], 8), "the picture in its box: {:?}", at(&f, 0.5, 0.82));
    assert!(near(at(&f, 0.5, 0.05), [255, 255, 255], 8), "what's under, round them: {:?}", at(&f, 0.5, 0.05));
    assert!(near(at(&f, 0.2, 0.82), [255, 255, 255], 8), "nothing outside the picture's box");
}

#[test]
fn a_speaker_slot_shows_whoever_follow_the_speaker_has_on() {
    let p = cameras_in(vec![slot(SlotShows::Speaker, LEFT)], |l| {
        l.follow = Some(Follow { mics: Vec::new(), cuts: vec![(0, 0), (2_000, 1)] });
    });
    let Some(mut r) = renderer(p.first()) else { return };
    assert!(near(at(&r.frame(1_000), 0.25, 0.35), [255, 0, 0], 8), "A talking");
    assert!(near(at(&r.frame(3_000), 0.25, 0.35), [0, 0, 255], 8), "then B");
}

#[test]
fn a_slots_shadow_darkens_what_is_under_it_just_below_the_slot() {
    let below = (0.25, LEFT.1 + LEFT.3 + 2.0 / H as f32);
    let shadowed = |shadow: u8| {
        let p = cameras_in(vec![CustomSlot { shadow, ..slot(SlotShows::Camera(0), LEFT) }], |_| {});
        Some(at(&renderer(p.first())?.frame(1_000), below.0, below.1))
    };
    let Some(plain) = shadowed(0) else { return };
    let strong = shadowed(2).unwrap();
    assert!(near(plain, [255, 255, 255], 8), "no shadow: {plain:?}");
    assert!(strong[0] < plain[0] - 12, "a strong shadow: {strong:?}");
}
