//! What the Editor's motion blur on the zoom track and clips' moves costs, and what it looks
//! like: `cargo run -p lightair-render --release --example seq_blur_cost -- <screen video>
//! <camera video> <out folder>`. A 1080p60 canvas: the screen on the main track, the camera as a
//! bubble over it; a zoom on the zoom track at 1 s; the bubble resting, then gliding slowly
//! (4–6 s) and fast (6–6.3 s). Prints the time per frame (decode, draw and read-back) with the
//! blur off and on for each stretch, checks frames at rest are byte-identical with it on and
//! off, and writes stills (mid-zoom, mid fast glide) as PPMs.

use std::time::Instant;

use lightair_render::edit::{Focus, Zoom};
use lightair_render::seqrender::SequenceRenderer;
use lightair_render::sequence::{Keyframe, Media, Project, Transform};

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 4 {
        eprintln!("seq_blur_cost <screen video> <camera video> <out folder>");
        std::process::exit(2);
    }
    let out = std::path::PathBuf::from(&args[3]);
    std::fs::create_dir_all(&out).unwrap();
    let mut project = Project::new("", (1920, 1080), 60);
    let mut seq = project.first_mut();
    let screen = seq.add_media(Media::from_file(std::path::Path::new(&args[1])).expect("a video"));
    let camera = seq.add_media(Media::from_file(std::path::Path::new(&args[2])).expect("a video"));
    seq.append(screen).unwrap();
    let bubble = seq.place(camera, 0, None).unwrap();
    let at = |x: f32, y: f32| Transform { x, y, scale: 0.28, ..Transform::default() };
    if let Some(c) = seq.clip_mut(bubble) {
        c.keyframes = vec![
            Keyframe { at_ms: 4_000, transform: at(640.0, 340.0) },
            Keyframe { at_ms: 6_000, transform: at(440.0, 340.0) },
            Keyframe { at_ms: 6_300, transform: at(-640.0, 340.0) },
        ];
    }
    seq.zooms = vec![Zoom {
        start_ms: 1_000,
        end_ms: 3_500,
        scale: 2.0,
        focus: Focus::Point { x: 0.3, y: 0.35 },
        auto: false,
        loupe: None,
    }];
    let stretches = [
        ("still", 0, 800),
        ("zoom in", 1_000, 1_600),
        ("zoomed, at rest", 2_800, 3_300),
        ("slow glide", 4_200, 5_000),
        ("fast glide", 6_000, 6_300),
    ];
    let mut kept: Vec<Vec<Vec<u8>>> = Vec::new();
    for most in [0usize, 8, 24] {
        let mut r = SequenceRenderer::new(seq.view()).unwrap();
        r.set_motion_blur_samples(most);
        r.frame(0);
        let mut frames = Vec::new();
        for (what, from, to) in stretches {
            let (mut n, mut worst) = (0, 0.0f64);
            let t0 = Instant::now();
            let mut t = from;
            while t < to {
                let f0 = Instant::now();
                let f = r.frame(t);
                worst = worst.max(f0.elapsed().as_secs_f64() * 1000.0);
                if what.contains("rest") || what == "still" {
                    frames.push(f);
                }
                n += 1;
                t += 1000 / 60;
            }
            let ms = t0.elapsed().as_secs_f64() * 1000.0 / n as f64;
            eprintln!("samples ≤{most:2}  {what:16} {ms:5.1} ms a frame (worst {worst:5.1})");
        }
        for (name, t) in [("zoom", 1_250u64), ("glide", 6_150)] {
            let f = r.frame(t);
            let mut ppm = b"P6 1920 1080 255\n".to_vec();
            for px in f.chunks(4) {
                ppm.extend_from_slice(&px[..3]);
            }
            std::fs::write(out.join(format!("{name}-{most}.ppm")), ppm).unwrap();
        }
        kept.push(frames);
    }
    for (m, f) in kept.iter().enumerate().skip(1) {
        for (i, (x, y)) in f.iter().zip(&kept[0]).enumerate() {
            if x != y {
                let worst = x.iter().zip(y).map(|(a, b)| a.abs_diff(*b)).max().unwrap_or(0);
                let n = x.iter().zip(y).filter(|(a, b)| a != b).count();
                eprintln!("run {m}: rest frame {i} differs ({n} bytes, at most {worst})");
            }
        }
    }
    let same = kept.iter().all(|f| *f == kept[0]);
    eprintln!("frames at rest byte-identical with blur off and on: {same}");
}
