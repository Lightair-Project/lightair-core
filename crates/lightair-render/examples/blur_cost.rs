//! What motion blur costs and what it looks like:
//! `cargo run --release --example blur_cost -- <video> <out folder>`.
//! Makes an input log (a slow pointer, a fast sweep at 3 s, a fast diagonal at 4.5 s) and a zoom
//! in at 1 s, draws the take at 60 fps with blur off and on (180° shutter), prints the time per
//! frame while the camera moves, while only the pointer moves and at rest, and writes stills
//! (mid-zoom, mid-sweep, at rest) as PPMs.

use std::time::{Duration, Instant};

use lightair_render::edit::{Edit, Focus, Zoom};
use lightair_render::export::{Renderer, Source};
use lightair_store::input_log::{Entry, Record, Writer};

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let (video, out) = (std::path::PathBuf::from(&args[1]), std::path::PathBuf::from(&args[2]));
    std::fs::create_dir_all(&out).unwrap();
    let ms = Duration::from_millis;
    let mut recs = vec![
        Record { at: ms(0), entry: Entry::Display { x: 0.0, y: 0.0 } },
        Record { at: ms(0), entry: Entry::DisplaySize { w: 1920.0, h: 1080.0 } },
        Record { at: ms(0), entry: Entry::Move { x: 1400.0, y: 700.0 } },
    ];
    // sweeps: at 3.0 s across 100 ms, and at 4.5 s
    let at = |t: u64, x: f32, y: f32| Record { at: ms(t), entry: Entry::Move { x, y } };
    for i in 0..=10 {
        let k = i as f32 / 10.0;
        recs.push(at(3_000 + i * 10, 1400.0 - 700.0 * k, 700.0 - 100.0 * k));
    }
    recs.push(at(3_500, 700.0, 600.0));
    for i in 0..=10 {
        let k = i as f32 / 10.0;
        recs.push(at(4_500 + i * 10, 700.0 + 600.0 * k, 600.0 + 250.0 * k));
    }
    recs.push(at(6_000, 1300.0, 850.0));
    let log = out.join("input.lalog");
    let mut w = Writer::create(&log, true).unwrap();
    w.write(&recs).unwrap();
    w.flush().unwrap();

    let mut edit = Edit::new(8_000);
    edit.zooms =
        vec![Zoom { start_ms: 1_000, end_ms: 7_000, scale: 2.0, focus: Focus::Point { x: 0.7, y: 0.6 }, auto: false, loupe: None }];
    edit.backdrop = lightair_render::sequence::Background::of_screen_backdrop(0);
    edit.look.padding = 0.05;
    for (name, on) in [("off", false), ("on", true)] {
        edit.look.motion_blur = on;
        let mut r =
            Renderer::new(Source { video: video.clone(), audio: vec![], log: Some(log.clone()) }, &edit).unwrap();
        for (what, from, to) in [
            ("camera moving (1.0-1.8 s)", 1_000, 1_800),
            ("pointer sweep (3.0-3.2 s)", 3_000, 3_200),
            ("at rest (5.0-5.8 s)", 5_000, 5_800),
        ] {
            let mut n = 0;
            let t0 = Instant::now();
            r.frames(from, 60.0, |t, _| {
                n += 1;
                t < to
            })
            .unwrap();
            println!(
                "blur {name}: {what}: {:.2} ms/frame over {n} frames",
                t0.elapsed().as_secs_f64() * 1000.0 / n as f64
            );
        }
        for (what, t) in [("zoom", 1_150), ("pointer", 3_050), ("pointer2", 4_550), ("rest", 5_500)] {
            let mut frame = None;
            r.frames(t, 60.0, |_, rgba| {
                frame = Some(rgba);
                false
            })
            .unwrap();
            let rgba = frame.unwrap();
            let (w, h) = r.size();
            let mut ppm = format!("P6\n{w} {h}\n255\n").into_bytes();
            for px in rgba.as_chunks::<4>().0 {
                ppm.extend_from_slice(&px[..3]);
            }
            std::fs::write(out.join(format!("{what}-{name}.ppm")), ppm).unwrap();
        }
    }
}
