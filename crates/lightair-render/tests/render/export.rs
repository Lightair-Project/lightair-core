//! A studio_take through an edit: cut, sped up, zoomed, with the pointer, drawn frame by frame at
//! the result's length and size. Needs a GPU.

use std::path::Path;
use std::time::Duration;

use lightair_render::edit::{Edit, Focus, Zoom};
use lightair_render::export::{Renderer, Source};
use lightair_store::input_log::{Entry, Record, Writer};

use crate::support::{moving_card, tone};

fn make_studio_take(dir: &Path) -> bool {
    if moving_card(dir, "screen.mp4", (320, 200), 30, 6).is_none() {
        return false;
    }
    tone(dir, "Audio - Mic.wav", 440.0, 6.0);
    let mut w = Writer::create(&dir.join("input.bin"), true).unwrap();
    let ms = Duration::from_millis;
    w.write(&[
        Record { at: ms(0), entry: Entry::DisplaySize { w: 320.0, h: 200.0 } },
        Record { at: ms(0), entry: Entry::Move { x: 40.0, y: 40.0 } },
        Record { at: ms(1_000), entry: Entry::Move { x: 200.0, y: 120.0 } },
        Record { at: ms(1_500), entry: Entry::Down { button: 0, x: 200.0, y: 120.0 } },
    ])
    .unwrap();
    w.flush().unwrap();
    let studio_take = serde_json::json!({
        "video": [{"name": "Screen", "file": "screen.mp4", "width": 320, "height": 200}],
        "audio": ["Audio - Mic.wav"],
        "input": "input.bin",
    });
    std::fs::write(dir.join("take.json"), serde_json::to_vec(&studio_take).unwrap()).unwrap();
    true
}

#[test]
fn a_take_is_drawn_through_its_edit() {
    let dir = tempfile::tempdir().unwrap();
    if !make_studio_take(dir.path()) {
        return;
    }
    let source = Source::of_studio_take(dir.path()).expect("a take");
    let mut edit = Edit::new(6_000);
    edit.size = (640, 360);
    edit.split(2_000);
    edit.split(3_000);
    edit.remove_clip_at(2_500); // 2–3 s cut
    edit.clips[1].speed = 2.0; // 3–6 s at twice the speed: 1.5 s
    edit.zooms.push(Zoom {
        start_ms: 1_000,
        end_ms: 2_000,
        scale: 2.0,
        focus: Focus::Pointer,
        auto: false,
        loupe: None,
        ..Zoom::new(0, 0, 1.0, Focus::Pointer)
    });
    let mut r = match Renderer::new(source, &edit) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("no renderer here ({e}); skipping");
            return;
        }
    };
    assert_eq!(r.duration_ms(), 3_500);
    // the middle of the result is the middle of the screen (no zoom yet); the corner is off it
    let (x, y) = r.screen_point((320.0, 180.0), 200).unwrap();
    assert!((x - 0.5).abs() < 0.01 && (y - 0.5).abs() < 0.01, "{x} {y}");
    assert!(r.screen_point((2.0, 2.0), 200).is_none());
    let still = r.frame_at(1_800).unwrap();
    assert_eq!(still.len(), 640 * 360 * 4);
    // the whole result, frame by frame: 3.5 s at 30 fps, each at the edit's size, in time order
    let mut times = Vec::new();
    r.frames(0, 30.0, |t, rgba| {
        assert_eq!(rgba.len(), 640 * 360 * 4, "at {t} ms");
        times.push(t);
        true
    })
    .unwrap();
    assert_eq!(times.len(), 105, "{times:?}");
    assert!(times.windows(2).all(|w| w[0] < w[1]) && *times.last().unwrap() < 3_500, "{times:?}");
    // at 15 fps, from the middle: the second half's frames only
    let mut n = 0;
    r.frames(1_750, 15.0, |t, _| {
        assert!(t >= 1_700, "{t} ms");
        n += 1;
        true
    })
    .unwrap();
    assert!((26..=27).contains(&n), "{n} frames");
}
