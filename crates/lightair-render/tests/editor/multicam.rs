//! Multicam: angles lined up by their sound; cuts switched at the playhead; a cut shows its
//! angle at the multicam's time and sounds as the chosen sound angle.

use lightair_model::Id;
use lightair_render::mix::Mix;
use lightair_render::multicam::{Angle, Multicam};
use lightair_render::sequence::Project;

use crate::{left, medium, project, px, renderer};

/// A multicam of `files` starting at those offsets (ms of its time), its sound from `sound`.
fn multicam(p: &mut Project, files: &[(&str, u64)], sound: Option<usize>) -> Id {
    let mut s = p.first_mut();
    let angles = files
        .iter()
        .map(|(f, offset_ms)| Angle { media: medium(&mut s, f), name: f.to_string(), offset_ms: *offset_ms })
        .collect();
    let mc = Multicam { id: Id::new(), name: "Cameras".into(), angles, sound };
    let id = mc.id;
    p.multicams.push(mc);
    id
}

#[test]
fn angles_are_lined_up_by_their_sound() {
    let mut p = project();
    let mut s = p.first_mut();
    // the first microphone started recording 1.234 s after the second
    let later = medium(&mut s, "/m/1234.bursts");
    let earlier = medium(&mut s, "/m/0.bursts");
    let id = p.make_multicam("Cameras", &[later, earlier]).unwrap().unwrap();
    let mc = p.multicams.iter().find(|m| m.id == id).unwrap();
    let offsets: Vec<(Id, u64)> = mc.angles.iter().map(|a| (a.media, a.offset_ms)).collect();
    assert_eq!(offsets, [(later, 1_234), (earlier, 0)]);
}

#[test]
fn switching_angle_at_the_playhead_cuts_the_clip_there() {
    let mut p = project();
    let id = multicam(&mut p, &[("/m/ff0000.solid", 0), ("/m/0000ff.solid", 0)], None);
    let (red, blue) = (p.multicams[0].angles[0].media, p.multicams[0].angles[1].media);
    let mut s = p.first_mut();
    let clip = s.place_multicam(id, 0, 0, None).unwrap();
    let part = s.switch_angle(clip, 1_500, 1).unwrap();
    let shown = |t: u64| s.video_at(t).iter().map(|(_, c)| (c.media, c.angle.map(|a| a.angle))).collect::<Vec<_>>();
    assert_eq!(shown(1_000), [(red, Some(0))]);
    assert_eq!(shown(2_000), [(blue, Some(1))]);
    assert_eq!(s.clip(part).unwrap().start_ms, 1_500);
}

#[test]
fn a_cut_shows_its_angle_at_the_multicams_time_and_nothing_before_that_angle_starts() {
    let mut p = project();
    let id = multicam(&mut p, &[("/m/ff0000.solid", 0), ("/m/0000ff.solid", 1_000)], None);
    p.first_mut().place_multicam(id, 1, 0, None).unwrap();
    let Some(mut r) = renderer(p.first()) else { return };
    assert_eq!(px(&r.frame(500), 320, 160, 90), [0, 0, 0], "the blue camera hasn't started yet");
    assert!(px(&r.frame(1_500), 320, 160, 90)[2] > 200, "then it shows");
}

#[test]
fn every_cut_sounds_as_the_chosen_sound_angle_from_where_that_angle_starts() {
    const RATE: u32 = 1_000;
    let mut p = project();
    // the second camera starts a second later; its sound is the one every cut plays
    let id = multicam(&mut p, &[("/m/0.2.cam", 0), ("/m/0.6.cam", 1_000)], Some(1));
    p.first_mut().place_multicam(id, 0, 0, None).unwrap();
    let mix = Mix::new(p.first(), RATE).unwrap().unwrap().render(0, 4 * RATE as usize);
    assert_eq!(left(&mix, RATE, 500), 0.0, "the sound camera hasn't started");
    assert!((left(&mix, RATE, 2_000) - 0.6).abs() < 1e-3, "{}", left(&mix, RATE, 2_000));
}

#[test]
#[ignore = "sound::sources: an audio-only angle chosen as a multicam's sound is silent (its cuts sit on a video track)"]
fn a_microphone_chosen_as_the_sound_angle_is_heard() {
    const RATE: u32 = 1_000;
    let mut p = project();
    let id = multicam(&mut p, &[("/m/ff0000.solid", 0), ("/m/0.3.dc", 0)], Some(1));
    p.first_mut().place_multicam(id, 0, 0, None).unwrap();
    let mix = Mix::new(p.first(), RATE).unwrap();
    let level = mix.map(|m| left(&m.render(0, 2 * RATE as usize), RATE, 1_000));
    assert_eq!(level, Some(0.3), "the microphone's sound under the camera's picture");
}
