//! A project's canvases: named by their shape, copied to another size with their pictures
//! refitted, edited apart, never all deleted; media shared by them all.

use lightair_render::keys::Key;
use lightair_render::sequence::{Content, Project, Refit, TextStyle, TrackKind};

use crate::{backend, clip_on_new_track, medium};

/// A 1920×1080 project with a 16:9 picture on its first canvas, edited by `edit`; the picture
/// clip's id.
fn landscape(edit: impl FnOnce(&mut lightair_render::sequence::Clip)) -> (Project, lightair_model::Id) {
    backend::install();
    let mut p = Project::new("", (1920, 1080), 30);
    let mut s = p.first_mut();
    s.tracks.clear();
    let m = medium(&mut s, "/m/ff0000.solid");
    let c = clip_on_new_track(&mut s, TrackKind::Video, m, 0, edit);
    (p, c)
}

#[test]
fn a_new_canvas_is_named_by_its_shape_and_a_taken_name_gets_a_number() {
    let mut p = Project::new("", (1920, 1080), 30);
    p.add_canvas(None, (1080, 1920), 30.0);
    p.add_canvas(None, (1080, 1920), 30.0);
    p.add_canvas(None, (1080, 1080), 30.0);
    let names: Vec<&str> = p.canvases.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, ["Landscape", "Vertical", "Vertical 2", "Square"]);
}

#[test]
fn a_copied_canvas_comes_after_its_original_and_is_edited_apart_from_it() {
    let (mut p, clip) = landscape(|_| {});
    let other = p.add_canvas(Some("Other"), (1920, 1080), 30.0);
    let original = p.canvases[0].id;
    let copy = p.copy_canvas(original, (1920, 1080), Refit::Fit, Some("Copy")).unwrap();
    assert_eq!(p.canvas_index(copy), Some(1), "just after the original");
    assert_eq!(p.canvas_index(other), Some(2));
    // the copy's clip is its own: a selection never matches both
    let copied = p.canvas(copy).unwrap().sequence.tracks[0].clips[0].id;
    assert_ne!(copied, clip);
    p.seq_mut(copy).unwrap().clip_mut(copied).unwrap().transform.x = 300.0;
    assert_eq!(p.seq(original).unwrap().clip(clip).unwrap().transform.x, 0.0, "the original is untouched");
    assert_eq!(p.media.len(), 1, "the media are shared, not copied");
}

#[test]
fn a_picture_copied_to_a_vertical_canvas_stays_whole_where_it_was_in_the_frame() {
    // a half-size picture a quarter of the frame right of the middle, moving to the left
    let (mut p, _) = landscape(|c| {
        c.transform.x = 480.0;
        c.transform.scale = 0.5;
        c.anim.insert("x".into(), vec![Key::new(0, 480.0), Key::new(1_000, -480.0)]);
    });
    let original = p.canvases[0].id;
    let copy = p.copy_canvas(original, (1080, 1920), Refit::Fit, None).unwrap();
    let s = p.seq(copy).unwrap();
    let c = &s.tracks[0].clips[0];
    // where its middle is, as a share of the frame's width, now and along its move
    let share = |x: f32, w: f32| 0.5 + x / w;
    for t in [0, 1_000] {
        let before = share(p.canvases[0].sequence.tracks[0].clips[0].transform_at(t).x, 1920.0);
        let after = share(c.transform_at(t).x, 1080.0);
        assert!((before - after).abs() < 1e-4, "at {t} ms: {before} of the width, then {after}");
    }
    assert_eq!(c.transform.scale, 0.5, "fitted to the new frame at the same size: whole");
}

#[test]
fn fill_makes_a_picture_that_filled_the_old_frame_fill_the_new_one_and_leaves_the_others() {
    let (mut p, _) = landscape(|_| {});
    let original = p.canvases[0].id;
    // a second, small picture
    let m = p.media[0].id;
    clip_on_new_track(&mut p.first_mut(), TrackKind::Video, m, 0, |c| c.transform.scale = 0.4);
    let copy = p.copy_canvas(original, (1080, 1920), Refit::Fill, None).unwrap();
    let s = p.seq(copy).unwrap();
    let scale_of = |i: usize| s.tracks[i].clips[0].transform.scale;
    // a 16:9 picture fitted to 1080×1920 is 1080 wide and 607.5 high: filling, it's 1920 high
    let full = scale_of(1);
    assert!(607.5 * full >= 1919.0 && 607.5 * full < 1925.0, "the full-frame picture's height: {}", 607.5 * full);
    assert_eq!(scale_of(0), 0.4, "a picture that didn't fill the frame keeps its size");
}

#[test]
fn a_titles_size_and_its_size_keys_scale_together_when_its_canvas_is_copied() {
    backend::install();
    let mut p = Project::new("", (1920, 1080), 30);
    let title = p.first_mut().place_content(Content::Text(TextStyle::title("Hi")), 0, 2_000);
    let mut s = p.first_mut();
    s.clip_mut(title).unwrap().anim.insert("text.size".into(), vec![Key::new(0, 96.0), Key::new(1_000, 192.0)]);
    let copy = p.copy_canvas(p.canvases[0].id, (1080, 1920), Refit::Fit, None).unwrap();
    let s = p.seq(copy).unwrap();
    let c = s.clip(s.tracks[0].clips[0].id).unwrap();
    let Some(Content::Text(t)) = c.content_at(1_000) else { panic!("a title") };
    let Some(Content::Text(base)) = &c.content else { panic!("a title") };
    // the title takes the same share of the narrower frame's width, keyed or not
    assert!((base.size / 1080.0 - 96.0 / 1920.0).abs() < 1e-5, "{}", base.size);
    assert!((t.size / 1080.0 - 192.0 / 1920.0).abs() < 1e-5, "keyed: {}", t.size);
    assert!((base.width / 1080.0 - 1600.0 / 1920.0).abs() < 1e-5, "its wrap width: {}", base.width);
}

#[test]
fn a_project_always_keeps_a_canvas() {
    let mut p = Project::new("", (1920, 1080), 30);
    let first = p.canvases[0].id;
    assert!(!p.delete_canvas(first), "the only canvas stays");
    let second = p.add_canvas(None, (1080, 1920), 30.0);
    assert!(p.delete_canvas(first));
    assert!(!p.delete_canvas(second));
    assert_eq!(p.canvases.len(), 1);
}

#[test]
fn removing_a_medium_takes_its_clips_off_every_canvas_and_leaves_titles() {
    let (mut p, _) = landscape(|_| {});
    let m = p.media[0].id;
    p.first_mut().append(m).unwrap();
    p.first_mut().place_content(Content::Text(TextStyle::title("Hi")), 0, 2_000);
    p.copy_canvas(p.canvases[0].id, (1080, 1920), Refit::Fit, None).unwrap();
    assert_eq!(p.remove_media(m), 4, "two clips on each canvas");
    assert!(p.media(m).is_none());
    for c in &p.canvases {
        let left: Vec<_> = c.sequence.tracks.iter().flat_map(|t| &t.clips).collect();
        assert_eq!(left.len(), 1, "{}: only the title", c.name);
        assert!(left[0].content.is_some());
    }
}
