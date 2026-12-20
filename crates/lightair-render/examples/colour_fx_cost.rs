//! What the Editor's sharpen, denoise, chroma key and grade add to a 1080p frame, and what they
//! look like: `cargo run -p lightair-render --release --example colour_fx_cost -- <video>
//! <out folder>`. Draws consecutive frames of the clip with each effect off and on, prints the
//! time per frame (decode, draw and read-back; the difference to "off" is the effect's own), and
//! writes a still of each as a PPM.

use std::time::Instant;

use lightair_render::seqrender::SequenceRenderer;
use lightair_render::sequence::{ClipEffect, Keyer, Media, Project};

fn settings(pairs: &[(&str, f64)]) -> serde_json::Map<String, serde_json::Value> {
    pairs.iter().map(|(k, v)| (k.to_string(), serde_json::json!(v))).collect()
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 3 {
        eprintln!("colour_fx_cost <video> <out folder>");
        std::process::exit(2);
    }
    let out = std::path::PathBuf::from(&args[2]);
    std::fs::create_dir_all(&out).unwrap();
    let cases: Vec<(&str, Vec<ClipEffect>, Option<Keyer>)> = vec![
        ("off", vec![], None),
        ("sharpen", vec![ClipEffect::new("fx.sharpen", settings(&[("amount", 1.0), ("radius", 1.5)]))], None),
        (
            "denoise-spatial",
            vec![ClipEffect::new("fx.denoise", settings(&[("strength", 0.7), ("over_time", 0.0)]))],
            None,
        ),
        (
            "denoise-time",
            vec![ClipEffect::new("fx.denoise", settings(&[("strength", 0.7), ("over_time", 1.0)]))],
            None,
        ),
        ("key", vec![], Some(Keyer::green())),
    ];
    let mut base = 0.0f64;
    for (name, effects, key) in cases {
        let mut project = Project::new("", (1920, 1080), 30);
        let mut seq = project.first_mut();
        let media = seq.add_media(Media::from_file(std::path::Path::new(&args[1])).expect("a video"));
        let id = seq.append(media).unwrap();
        if let Some(c) = seq.clip_mut(id) {
            c.effects = effects;
            c.key = key;
        }
        let mut r = SequenceRenderer::new(seq.view()).unwrap();
        r.frame(0);
        let (mut n, t0) = (0, Instant::now());
        let mut still = Vec::new();
        for i in 0..60u64 {
            let f = r.frame(500 + i * 1000 / 30);
            if i == 30 {
                still = f;
            }
            n += 1;
        }
        let ms = t0.elapsed().as_secs_f64() * 1000.0 / n as f64;
        // the same frame again: no decoding, so what's left is the draw (the effects' share
        // is the difference to "off")
        let t1 = Instant::now();
        for _ in 0..60 {
            r.frame(500);
        }
        let again = t1.elapsed().as_secs_f64() * 1000.0 / 60.0;
        if name == "off" {
            base = again;
        }
        eprintln!(
            "{name:16} {ms:6.2} ms a frame playing, {again:6.2} ms drawn again   (+{:5.2} over off)",
            again - base
        );
        let mut ppm = b"P6 1920 1080 255\n".to_vec();
        for px in still.chunks(4) {
            ppm.extend_from_slice(&px[..3]);
        }
        std::fs::write(out.join(format!("{name}.ppm")), ppm).unwrap();
    }
}
