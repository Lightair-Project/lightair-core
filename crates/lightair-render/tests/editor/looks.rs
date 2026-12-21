//! The Studio's camera looks on an Editor clip: its colour grade drawn as Live grades; its
//! beauty and relight drawn from its camera's study of the faces, kept as it was written.

use lightair_render::looks::{mesh, study};
use lightair_render::sequence::{ClipEffect, Media, TrackKind};
use lightair_render::studio_grade;
use serde_json::json;

use crate::{clip_on_new_track, medium, near, project, px, renderer};

/// The middle of a clip of `file` with a `studio.grade` of `preset` at `amount` (0–100), at 1 s.
fn graded(file: &str, preset: &str, amount: f64) -> Option<[i32; 3]> {
    let mut p = project();
    let mut s = p.first_mut();
    let m = medium(&mut s, file);
    let settings = json!({"filter_preset": preset, "filter_preset_amt": amount});
    clip_on_new_track(&mut s, TrackKind::Video, m, 0, |c| {
        c.effects.push(ClipEffect::new(studio_grade::KIND, settings.as_object().unwrap().clone()))
    });
    Some(px(&renderer(p.first())?.frame(1_000), 320, 160, 90))
}

#[test]
fn a_studio_grade_draws_the_colours_lives_grade_gives() {
    let source = [0xC0, 0x80, 0x40];
    let Some(drawn) = graded("/grade/c08040.solid", "Portra", 100.0) else { return };
    let mut c = source.map(|v| v as f32 / 255.0);
    studio_grade::apply(&studio_grade::preset("Portra").unwrap(), &mut c);
    let want = c.map(|v| (v.clamp(0.0, 1.0) * 255.0).round() as i32);
    assert!(want.iter().zip(source).any(|(w, s)| (w - s as i32).abs() > 8), "the grade changes this colour: {want:?}");
    assert!(near(drawn, want, 6), "drawn {drawn:?}, Live's grade {want:?}");
}

#[test]
fn a_studio_grade_at_half_intensity_is_halfway_to_the_grade() {
    let Some(full) = graded("/grade/c08040.solid", "Portra", 100.0) else { return };
    let half = graded("/grade/c08040.solid", "Portra", 50.0).unwrap();
    let source = [0xC0, 0x80, 0x40];
    let want: Vec<i32> = (0..3).map(|i| (source[i] + full[i]) / 2).collect();
    assert!(near(half, [want[0], want[1], want[2]], 6), "half {half:?}, between {source:?} and {full:?}");
}

#[test]
fn a_studio_grade_with_no_preset_leaves_the_picture_as_it_is() {
    let Some(drawn) = graded("/grade/c08040.solid", "", 100.0) else { return };
    assert!(near(drawn, [0xC0, 0x80, 0x40], 3), "{drawn:?}");
}

/// One frame's study: a face in the middle of a 320×180 picture (the face mesh's points and its
/// irises), turned `turn` to the side, and everything in it skin.
fn a_face(turn: f32) -> study::Frame {
    let mut points: Vec<[f32; 2]> =
        mesh::POS.iter().map(|p| [0.5 + (p[0] + turn) * 6.0 / 320.0, 0.5 - p[1] * 6.0 / 180.0]).collect();
    // the irises: a centre and four points round each eye
    for eye in [33, 263] {
        let c = points[eye];
        points.extend([c, [c[0] + 0.004, c[1]], [c[0], c[1] - 0.006], [c[0] - 0.004, c[1]], [c[0], c[1] + 0.006]]);
    }
    study::Frame {
        found: true,
        points,
        size: (320, 180),
        seg: (0..32 * 18).flat_map(|_| [200u8, 180, 10, 255]).collect(),
        seg_size: (32, 18),
    }
}

/// A study of `media` written frame after frame.
fn write_study(media: &Media, frames: &[study::Frame]) {
    let mut w = study::Writer::create(media, 30.0, 0.0).unwrap();
    for f in frames {
        w.push(f).unwrap();
    }
    w.finish().unwrap();
}

#[test]
fn a_face_study_reads_back_as_it_was_written_frame_by_frame() {
    let mut p = project();
    let mut s = p.first_mut();
    let id = medium(&mut s, "/study-roundtrip/808080.solid");
    let media = s.media(id).unwrap().clone();
    let (a, b) = (a_face(0.0), study::Frame { found: false, ..a_face(4.0) });
    assert!(!study::studied(&media), "not studied before it's written");
    write_study(&media, &[a.clone(), b.clone()]);
    assert!(study::studied(&media));
    let kept = study::of(&media).expect("its study");
    assert_eq!((kept.index_at(0.0), kept.index_at(40.0), kept.index_at(10_000.0)), (Some(0), Some(1), Some(1)));
    for (i, want) in [a, b].iter().enumerate() {
        let got = kept.frame(i).unwrap();
        assert_eq!((got.found, &got.points, got.size), (want.found, &want.points, want.size), "frame {i}");
        assert_eq!((&got.seg, got.seg_size), (&want.seg, want.seg_size), "frame {i}'s segmentation");
    }
}

#[test]
fn a_study_given_up_leaves_the_camera_unstudied() {
    let mut p = project();
    let mut s = p.first_mut();
    let id = medium(&mut s, "/study-abandoned/808080.solid");
    let media = s.media(id).unwrap().clone();
    let mut w = study::Writer::create(&media, 30.0, 0.0).unwrap();
    w.push(&a_face(0.0)).unwrap();
    w.abandon();
    assert!(!study::studied(&media) && study::of(&media).is_none());
}

/// The frame at 1 s of a camera clip of `file` (studied with a face when `studied`) with `look`.
fn with_look(file: &str, studied: bool, look: (&str, serde_json::Value)) -> Option<Vec<u8>> {
    let mut p = project();
    let mut s = p.first_mut();
    let m = medium(&mut s, file);
    if studied {
        write_study(s.media(m).unwrap(), &[a_face(0.0), a_face(0.0), a_face(0.0)]);
    }
    let settings = look.1.as_object().cloned().unwrap_or_default();
    clip_on_new_track(&mut s, TrackKind::Video, m, 0, |c| c.effects.push(ClipEffect::new(look.0, settings)));
    Some(renderer(p.first())?.frame(1_000))
}

/// The most any channel of any pixel differs between two frames.
fn most_changed(a: &[u8], b: &[u8]) -> u8 {
    a.iter().zip(b).map(|(x, y)| x.abs_diff(*y)).max().unwrap_or(0)
}

#[test]
fn a_studied_cameras_beauty_and_relight_change_its_face_and_an_unstudied_one_is_drawn_as_it_is() {
    for look in [
        ("studio.beauty", json!({"makeup_preset": "Bronze Glam", "redness": 40})),
        ("studio.light", json!({"light_preset": "Rembrandt"})),
    ] {
        let name = look.0.rsplit('.').next().unwrap();
        let Some(plain) = with_look(&format!("/{name}-plain/808080.solid"), false, look.clone()) else { return };
        let looked = with_look(&format!("/{name}-face/808080.solid"), true, look.clone()).unwrap();
        assert!(near(px(&plain, 320, 160, 90), [128, 128, 128], 2), "{name}: unstudied, as it is");
        assert!(most_changed(&plain, &looked) > 12, "{name}: the face drawn with its look");
    }
}
