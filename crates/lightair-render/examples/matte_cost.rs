//! What a camera's background blur and removal cost, and what they look like:
//! `cargo run -p lightair-render --release --example matte_cost -- <camera video> <out folder>`.
//! Studies the clip's person mattes once (time per frame), then draws a 1080p canvas with the
//! camera filling it: as recorded, its background blurred (60 %) and removed over a colour, each
//! from the studied mattes, and blurred from mattes found frame by frame (not studied yet). Prints
//! the time per frame of each and writes stills as PPMs.

use std::time::Instant;

use lightair_render::cam_background::Look;
use lightair_render::seqrender::SequenceRenderer;
use lightair_render::sequence::{CamBackground, Media, Project, TakeRole};

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 3 {
        eprintln!("matte_cost <camera video> <out folder>");
        std::process::exit(2);
    }
    let out = std::path::PathBuf::from(&args[2]);
    std::fs::create_dir_all(&out).unwrap();
    let media = Media::from_file(std::path::Path::new(&args[1])).expect("a video");
    let len = media.duration_ms;
    let t0 = Instant::now();
    let mut frames = 0;
    let file = lightair_render::matte::analyse(&media, (0, len), lightair_render::matte::Mode::Refined, |_| {
        frames += 1;
        true
    })
    .expect("studied");
    let s = t0.elapsed().as_secs_f64();
    eprintln!(
        "studied {frames} frames in {s:.1} s ({:.1} ms a frame), {} KB kept",
        s * 1000.0 / frames.max(1) as f64,
        std::fs::metadata(&file).map(|m| m.len() / 1024).unwrap_or(0)
    );
    let mut project = Project::new("", (1920, 1080), 30);
    let mut seq = project.first_mut();
    let m = seq.add_media(media);
    let clip = seq.append(m).unwrap();
    seq.background = Some(lightair_render::sequence::Background::Color { color: 0x2B6CB0 });
    for (name, kind, studied) in
        [("none", 0, true), ("blur", 1, true), ("remove", 2, true), ("colour", 3, true), ("blur-live", 1, false)]
    {
        if let Some(c) = seq.clip_mut(clip) {
            c.role = Some(TakeRole::Camera);
            c.background = Some(CamBackground {
                look: Look { mode: kind, ..Look::default() },
                analysed: studied.then_some((0, len)),
            });
        }
        let mut r = SequenceRenderer::new(seq.view()).unwrap();
        r.frame(0);
        let (mut n, t0) = (0, Instant::now());
        let mut t = 1_000;
        while t < 4_000 {
            r.frame(t);
            n += 1;
            t += 33;
        }
        let ms = t0.elapsed().as_secs_f64() * 1000.0 / n as f64;
        eprintln!("{name:10} {ms:5.1} ms a frame");
        for at in [3_000u64, 6_000] {
            let f = r.frame(at);
            let mut ppm = b"P6 1920 1080 255\n".to_vec();
            for px in f.chunks(4) {
                ppm.extend_from_slice(&px[..3]);
            }
            std::fs::write(out.join(format!("{name}-{at}.ppm")), ppm).unwrap();
        }
    }
}
