//! Markers moved by a ripple; in and out marks deciding what's exported.

use lightair_render::sequence::{Marker, TrackKind};

use crate::{clip_on_new_track, medium, project};

#[test]
fn cutting_time_out_moves_the_markers_after_it_and_those_inside_land_at_the_cut() {
    let mut p = project();
    let mut s = p.first_mut();
    let m = medium(&mut s, "/m/ff0000.solid");
    let c = clip_on_new_track(&mut s, TrackKind::Video, m, 0, |_| {});
    for (at, name) in [(500, "before"), (1_500, "inside"), (3_000, "after")] {
        s.add_marker(Marker { name: name.into(), ..Marker::at(at) });
    }
    // a second (1–2 s of the clip's medium) taken out
    assert_eq!(s.cut_out(c, &[(1_000, 2_000)]), 1_000);
    let at: Vec<(&str, u64)> = s.markers.iter().map(|m| (m.name.as_str(), m.at_ms)).collect();
    assert_eq!(at, [("before", 500), ("inside", 1_000), ("after", 2_000)]);
}

#[test]
fn the_export_range_is_the_in_and_out_marks_within_the_timeline_or_all_of_it() {
    let mut p = project();
    let mut s = p.first_mut();
    let m = medium(&mut s, "/m/ff0000.solid");
    clip_on_new_track(&mut s, TrackKind::Video, m, 0, |_| {});
    assert_eq!(s.export_range(), (0, 4_000), "no marks: all of it");
    s.range = Some((1_000, 2_500));
    assert_eq!(s.export_range(), (1_000, 2_500));
    s.range = Some((1_000, 60_000));
    assert_eq!(s.export_range(), (1_000, 4_000), "an out past the end: to the end");
    s.range = Some((5_000, 6_000));
    assert_eq!(s.export_range(), (0, 4_000), "marks past the end: all of it");
}
