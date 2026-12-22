//! Overlays recorded side by side in one video: a `.slot` file reads as a video of its own
//! overlay alone, its box and its time, and a damaged one is refused.

use std::path::{Path, PathBuf};

use lightair_render::media;
use lightair_render::sequence::{Media, MediaKind};
use lightair_render::slots::Slot;

/// A slot over `sheet` (a made-up 320×180 video of four seconds) in a folder of its own.
struct Made {
    dir: tempfile::TempDir,
}

impl Made {
    fn new() -> Made {
        crate::backend::install();
        Made { dir: tempfile::tempdir().unwrap() }
    }

    fn slot(&self, name: &str, sheet: &str, at: [u32; 4], from_ms: u64, to_ms: Option<u64>) -> PathBuf {
        let path = self.dir.path().join(format!("{name}.slot"));
        Slot { sheet: sheet.into(), sheet_size: (320, 180), at, from_ms, to_ms }.write(&path).unwrap();
        path
    }
}

/// The colours in a picture of `w` pixels across, first and last of its rows.
fn ends(rgba: &[u8], w: usize) -> [u8; 4] {
    let last = rgba.len() - 4;
    [rgba[0], rgba[(w - 1) * 4], rgba[last - (w - 1) * 4], rgba[last]]
}

#[test]
fn a_slot_is_a_silent_video_of_its_own_box_at_its_own_size() {
    let made = Made::new();
    // the grey middle band of black, grey and white, and its box a little into the white
    let grey = made.slot("grey", "bands.grade", [112, 16, 96, 64], 0, None);
    let edge = made.slot("edge", "bands.grade", [200, 0, 40, 180], 0, None);
    let m = Media::from_file(&grey).unwrap();
    assert_eq!((m.kind, m.width, m.height, m.duration_ms), (MediaKind::Video, 96, 64, 4_000));
    assert!(m.audio.is_empty());
    assert_eq!(ends(&media::frame_at(&grey, 500, (96, 64)).unwrap(), 96), [128; 4]);
    assert_eq!(ends(&media::frame_at(&edge, 500, (40, 180)).unwrap(), 40), [128, 255, 128, 255]);
}

/// Every picture of `path` from `from_ms` at 10 a second: (its time, its grey).
fn play(path: &Path, from_ms: u64) -> Vec<(u64, u8)> {
    let mut r = media::backend().video(path, from_ms, 10.0, (32, 32)).unwrap();
    let (mut out, mut buf) = (Vec::new(), Vec::new());
    loop {
        let t = r.next_ms();
        if !r.next(&mut buf) {
            return out;
        }
        out.push((t, buf[0]));
    }
}

#[test]
fn an_overlay_plays_only_while_the_place_was_its_own() {
    let made = Made::new();
    // (the sheet's grey says its time: a level every 20 ms)
    let slot = made.slot("mid", "s.clock", [0, 0, 32, 32], 1_000, Some(2_000));
    assert_eq!(Media::from_file(&slot).unwrap().duration_ms, 1_000);
    let all = play(&slot, 0);
    let expected: Vec<(u64, u8)> = (0..10).map(|i| (i * 100, (50 + i * 5) as u8)).collect();
    assert_eq!(all, expected, "from the moment it got the place, to when it lost it");
    assert_eq!(media::frame_at(&slot, 400, (32, 32)).unwrap()[0], 70);
}

#[test]
fn overlays_of_one_video_read_in_step_or_apart_each_get_their_own_moment() {
    let made = Made::new();
    let a = made.slot("a", "s.clock", [0, 0, 32, 32], 0, None);
    let b = made.slot("b", "s.clock", [64, 0, 32, 32], 0, None);
    let late = made.slot("late", "s.clock", [128, 0, 32, 32], 2_000, None);
    let open = |p: &Path, from: u64| media::backend().video(p, from, 10.0, (32, 32)).unwrap();
    let (mut a, mut b, mut late) = (open(&a, 0), open(&b, 0), open(&late, 0));
    let mut buf = Vec::new();
    let mut grey = |r: &mut Box<dyn media::VideoReader>| {
        assert!(r.next(&mut buf));
        buf[0]
    };
    for i in 0..5u8 {
        assert_eq!([grey(&mut a), grey(&mut b), grey(&mut late)], [i * 5, i * 5, 100 + i * 5], "picture {i}");
    }
    // one runs on far ahead of the other, which still gets its own next
    for i in 5..25u8 {
        assert_eq!(grey(&mut a), i * 5);
    }
    assert_eq!(grey(&mut b), 25);
    // and a seek back
    assert!(a.seek(300));
    assert_eq!(grey(&mut a), 15);
}

#[test]
fn a_filmstrip_is_the_overlays_own_pictures() {
    let made = Made::new();
    let slot = made.slot("strip", "s.clock", [32, 32, 64, 64], 1_000, Some(3_000));
    let strip = media::backend().thumbnails(&slot, 500, (16, 16), false).unwrap();
    let greys: Vec<u8> = strip.iter().map(|t| t[0]).collect();
    assert_eq!(greys, [50, 75, 100, 125]);
}

#[test]
fn a_damaged_slot_file_is_refused() {
    let made = Made::new();
    let refused = |path: &Path, why: &str| {
        assert!(Media::from_file(path).is_err(), "{why}");
        assert!(media::frame_at(path, 0, (32, 32)).is_err(), "{why}");
    };
    let boxes = [
        ("past the right edge", [300, 0, 32, 32]),
        ("past the bottom", [0, 170, 32, 32]),
        ("nothing wide", [0, 0, 0, 32]),
        ("so far over that it wraps round", [u32::MAX - 15, 0, 32, 32]),
    ];
    for (why, at) in boxes {
        refused(&made.slot("bad", "s.clock", at, 0, None), why);
    }
    refused(&made.slot("bad", "", [0, 0, 32, 32], 0, None), "no video named");
    refused(&made.slot("bad", "..", [0, 0, 32, 32], 0, None), "a folder, not a video");
    let cut = made.dir.path().join("cut.slot");
    std::fs::write(&cut, r#"{"sheet": "s.clock", "sheet_size": [320, "#).unwrap();
    refused(&cut, "half a file");
}
