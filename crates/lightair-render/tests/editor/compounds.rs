//! Compound clips: clips made one and broken apart again with the timeline as it was; a
//! compound clip's picture and sound are its contents', from its in point.

use lightair_render::mix::Mix;
use lightair_render::sequence::{Content, TextStyle, TrackKind};

use crate::{clip_on_new_track, left, medium, project, px, renderer};

/// (start, in, out) of a clip.
fn span(s: &lightair_render::sequence::Sequence, id: lightair_model::Id) -> (u64, u64, u64) {
    let c = s.clip(id).unwrap();
    (c.start_ms, c.in_ms, c.out_ms)
}

#[test]
fn a_compound_clip_takes_its_clips_place_and_breaking_it_apart_puts_them_back() {
    let mut p = project();
    let canvas = p.canvases[0].id;
    let mut s = p.first_mut();
    let red = medium(&mut s, "/m/ff0000.solid");
    let tone = medium(&mut s, "/m/0.4.dc");
    let picture = clip_on_new_track(&mut s, TrackKind::Video, red, 1_000, |c| c.in_ms = 500);
    let sound = clip_on_new_track(&mut s, TrackKind::Audio, tone, 2_000, |_| {});
    let (spans, kinds) = ([span(&s, picture), span(&s, sound)], [TrackKind::Video, TrackKind::Audio]);
    let picture_track = s.find(picture).unwrap().0;

    let (compound, clip) = p.make_compound(canvas, &[picture, sound], "Both").unwrap();
    let s = p.seq(canvas).unwrap();
    assert!(s.clip(picture).is_none() && s.clip(sound).is_none(), "moved into the compound");
    assert_eq!(s.find(clip).unwrap().0, picture_track, "with a picture in it: on the picture's video track");
    let c = s.clip(clip).unwrap();
    assert_eq!((c.start_ms, c.end_ms()), (1_000, 6_000), "from the first one's start to the last one's end");
    assert_eq!(p.compound(compound).unwrap().sequence.duration_ms(), 5_000);

    let back = p.break_apart(canvas, clip);
    let s = p.seq(canvas).unwrap();
    assert!(s.clip(clip).is_none());
    let mut got: Vec<_> = back.iter().map(|id| (span(&s, *id), s.tracks[s.find(*id).unwrap().0].kind)).collect();
    got.sort_by_key(|(sp, _)| *sp);
    assert_eq!(got, spans.into_iter().zip(kinds).collect::<Vec<_>>(), "where and what they played");
}

/// Two sounds on two audio tracks: a 0.2 tone from 0 on the higher, a 0.3 tone from 1 s on the
/// lower (each ten seconds of 440 Hz), in files of the test's own. The project and the clips.
fn two_sounds(dir: &str) -> (lightair_render::sequence::Project, [lightair_model::Id; 2]) {
    let mut p = project();
    let mut s = p.first_mut();
    let (a, b) = (medium(&mut s, &format!("/{dir}/0.2@440.sine")), medium(&mut s, &format!("/{dir}/0.3@440.sine")));
    let upper = clip_on_new_track(&mut s, TrackKind::Audio, a, 0, |c| c.out_ms = 4_000);
    let lower = clip_on_new_track(&mut s, TrackKind::Audio, b, 1_000, |c| c.out_ms = 4_000);
    (p, [upper, lower])
}

#[test]
fn a_compound_of_sound_alone_sits_on_their_highest_audio_track_draws_nothing_and_sounds_as_they_did() {
    const RATE: u32 = 8_000;
    let (mut p, [upper, lower]) = two_sounds("sound-compound");
    let canvas = p.canvases[0].id;
    let upper_track = p.first().find(upper).unwrap().0;
    let before = Mix::new(p.first(), RATE).unwrap().unwrap();
    let (loud, samples) = (before.loudness((0, 5_000)).integrated.unwrap(), before.render(0, 5 * RATE as usize));

    let (_, clip) = p.make_compound(canvas, &[upper, lower], "Sound").unwrap();
    let s = p.seq(canvas).unwrap();
    let (t, _) = s.find(clip).unwrap();
    assert_eq!((t, s.tracks[t].kind), (upper_track, TrackKind::Audio), "on the higher audio track");
    assert!((0..5_000).step_by(500).all(|t| s.video_at(t).is_empty()), "nothing drawn");
    let after = Mix::new(s, RATE).unwrap().unwrap();
    let now = after.loudness((0, 5_000)).integrated.unwrap();
    assert!((now - loud).abs() < 0.01, "{loud} LUFS before, {now} after");
    let worst =
        after.render(0, 5 * RATE as usize).iter().zip(&samples).map(|(a, b)| (a - b).abs()).fold(0f32, f32::max);
    assert!(worst < 1e-3, "the same sound, sample by sample: {worst} apart");
}

#[test]
fn a_sound_only_compound_takes_a_free_audio_track_or_a_new_one_below_when_theirs_is_taken() {
    // the higher track taken over the span by a clip left out: the lower one, emptied, takes it
    let (mut p, [upper, lower]) = two_sounds("taken-once");
    let canvas = p.canvases[0].id;
    let mut s = p.first_mut();
    let other = s.media.last().unwrap().id;
    let upper_track = s.find(upper).unwrap().0;
    let lower_track = s.find(lower).unwrap().0;
    s.tracks[upper_track].clips.push(lightair_render::sequence::Clip::new(other, 4_500, 1_000));
    let (_, clip) = p.make_compound(canvas, &[upper, lower], "Sound").unwrap();
    assert_eq!(p.first().find(clip).unwrap().0, lower_track);

    // both taken: a new audio track below the others
    let (mut p, [upper, lower]) = two_sounds("taken-twice");
    let mut s = p.first_mut();
    let other = s.media.last().unwrap().id;
    let (ut, lt) = (s.find(upper).unwrap().0, s.find(lower).unwrap().0);
    s.tracks[ut].clips.push(lightair_render::sequence::Clip::new(other, 4_500, 1_000));
    s.tracks[lt].clips.insert(0, lightair_render::sequence::Clip::new(other, 0, 900));
    let tracks = s.tracks.len();
    let (_, clip) = p.make_compound(p.canvases[0].id, &[upper, lower], "Sound").unwrap();
    let s = p.first();
    let (t, _) = s.find(clip).unwrap();
    assert_eq!((s.tracks.len(), t, s.tracks[t].kind), (tracks + 1, tracks, TrackKind::Audio), "a new one, last");
}

#[test]
fn breaking_apart_a_sound_only_compound_puts_its_clips_back_on_audio_tracks() {
    let (mut p, clips) = two_sounds("sound-apart");
    let canvas = p.canvases[0].id;
    let spans: Vec<_> = clips.iter().map(|c| span(&p.first(), *c)).collect();
    let (_, clip) = p.make_compound(canvas, &clips, "Sound").unwrap();
    let back = p.break_apart(canvas, clip);
    let s = p.seq(canvas).unwrap();
    let mut got: Vec<_> = back.iter().map(|id| (span(&s, *id), s.tracks[s.find(*id).unwrap().0].kind)).collect();
    got.sort_by_key(|(sp, _)| *sp);
    assert_eq!(got, spans.into_iter().map(|sp| (sp, TrackKind::Audio)).collect::<Vec<_>>());
}

#[test]
fn breaking_apart_a_trimmed_compound_clip_puts_back_only_what_it_showed() {
    let mut p = project();
    let canvas = p.canvases[0].id;
    let mut s = p.first_mut();
    let red = medium(&mut s, "/m/ff0000.solid");
    let picture = clip_on_new_track(&mut s, TrackKind::Video, red, 0, |_| {});
    let (_, clip) = p.make_compound(canvas, &[picture], "Trimmed").unwrap();
    // its first 1.5 s trimmed off, then moved back to the start: it shows 1.5–4 s at 0–2.5 s
    let mut s = p.seq_mut(canvas).unwrap();
    s.trim_start(clip, 1_500);
    let track = s.find(clip).unwrap().0;
    assert!(s.move_clip(clip, track, 0));
    let back = p.break_apart(canvas, clip);
    let s = p.seq(canvas).unwrap();
    assert_eq!(back.len(), 1);
    assert_eq!(span(&s, back[0]), (0, 1_500, 4_000), "the picture from 1.5 s of its medium, at 0");
}

#[test]
fn a_compound_clip_sounds_as_its_contents_at_its_own_volume() {
    const RATE: u32 = 1_000;
    let mut p = project();
    let canvas = p.canvases[0].id;
    let mut s = p.first_mut();
    let tone = medium(&mut s, "/m/0.4.dc");
    let title = s.place_content(Content::Text(TextStyle::title("Hi")), 1_000, 1_000);
    let sound = clip_on_new_track(&mut s, TrackKind::Audio, tone, 1_500, |_| {});
    let (_, clip) = p.make_compound(canvas, &[title, sound], "Sound").unwrap();
    p.seq_mut(canvas).unwrap().clip_mut(clip).unwrap().volume = 0.5;
    let mix = Mix::new(p.first(), RATE).unwrap().unwrap().render(0, 6 * RATE as usize);
    assert_eq!(left(&mix, RATE, 1_200), 0.0, "its sound starts half a second in");
    assert!((left(&mix, RATE, 3_000) - 0.2).abs() < 1e-3, "{}", left(&mix, RATE, 3_000));
    assert_eq!(left(&mix, RATE, 5_700), 0.0, "and ends with it");
}

#[test]
fn a_compound_clip_shows_its_contents_from_its_in_point() {
    let mut p = project();
    let canvas = p.canvases[0].id;
    let mut s = p.first_mut();
    let (red, blue) = (medium(&mut s, "/m/ff0000.solid"), medium(&mut s, "/m/0000ff.solid"));
    let a = clip_on_new_track(&mut s, TrackKind::Video, red, 0, |_| {});
    let t = s.find(a).unwrap().0;
    let b = lightair_render::sequence::Clip::new(blue, 4_000, 4_000);
    let b_id = b.id;
    s.tracks[t].clips.push(b);
    let (_, clip) = p.make_compound(canvas, &[a, b_id], "Red, then blue").unwrap();
    let Some(mut r) = renderer(p.first()) else { return };
    assert!(px(&r.frame(500), 320, 160, 90)[0] > 200, "red first");
    // the first four seconds trimmed off and moved to the start: blue from its first frame
    let mut s = p.seq_mut(canvas).unwrap();
    s.trim_start(clip, 4_000);
    let track = s.find(clip).unwrap().0;
    assert!(s.move_clip(clip, track, 0));
    r.set(p.first()).unwrap();
    let f = r.frame(500);
    assert!(px(&f, 320, 160, 90)[2] > 200 && px(&f, 320, 160, 90)[0] < 60, "{:?}", px(&f, 320, 160, 90));
}
