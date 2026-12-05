//! How fast the Editor's frames come: a measurement, not a test. Needs a GPU and videos to play.
//! `cargo run -p lightair-render --release --example editor_fps -- <video>…`

use std::time::Instant;

use lightair_render::seqrender::SequenceRenderer;
use lightair_render::sequence::{Media, Project};

fn main() {
    let files: Vec<String> = std::env::args().skip(1).collect();
    if files.is_empty() {
        eprintln!("editor_fps <video>…");
        std::process::exit(2);
    }
    for file in files {
        let src = std::path::Path::new(&file);
        let media = Media::from_file(src).expect("a video Lightair reads");
        let fps = lightair_render::media::probe(src).expect("a video").fps.max(1.0).round() as u32;
        let size = (media.width.max(2), media.height.max(2));
        let mut seq_project = Project::new("", size, fps);
        let mut seq = seq_project.first_mut();
        let m = seq.add_media(media);
        seq.append(m).unwrap();
        for preview in [None, Some((1280, 720))] {
            let mut r = SequenceRenderer::new(seq.view()).unwrap();
            r.set_preview(preview);
            r.frame(0);
            let start = Instant::now();
            let mut n = 0;
            r.play(0, |t, _| {
                n += 1;
                t < 4_000
            });
            let s = start.elapsed().as_secs_f64();
            eprintln!(
                "{}x{}@{fps}, frames at {:?}: {n} frames in {s:.2} s = {:.1} fps",
                size.0,
                size.1,
                r.out_size(),
                n as f64 / s
            );
        }
    }
}
