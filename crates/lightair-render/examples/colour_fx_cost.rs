//! What the Editor's sharpen, denoise, chroma key and grade add to a 1080p frame, and what they
//! look like: `cargo run -p lightair-render --release --example colour_fx_cost -- <video>
//! <out folder> [green screen video]`. Draws consecutive frames of the clip with each effect off and on, prints the
//! time per frame (decode, draw and read-back; the difference to "off" is the effect's own), and
//! writes a still of each as a PPM.

use std::time::Instant;

use lightair_render::grade::{Curves, Grade, Limit, Wheel};
use lightair_render::seqrender::SequenceRenderer;
use lightair_render::sequence::{ClipEffect, KeyView, Keyer, Mask, MaskShape, Media, Project};

type Case = (&'static str, Vec<ClipEffect>, Option<Keyer>, Option<Grade>);

thread_local! {
    /// The mask the "limit-mask" case grades inside.
    static MASK: std::cell::RefCell<Option<Mask>> = const { std::cell::RefCell::new(None) };
}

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
    let cases: Vec<Case> = vec![
        ("off", vec![], None, None),
        ("sharpen", vec![ClipEffect::new("fx.sharpen", settings(&[("amount", 1.0), ("radius", 1.5)]))], None, None),
        (
            "denoise-spatial",
            vec![ClipEffect::new("fx.denoise", settings(&[("strength", 0.7), ("over_time", 0.0)]))],
            None,
            None,
        ),
        (
            "denoise-time",
            vec![ClipEffect::new("fx.denoise", settings(&[("strength", 0.7), ("over_time", 1.0)]))],
            None,
            None,
        ),
        (
            "curves-hue",
            vec![],
            None,
            // the greens moved towards blue, the reds' colour taken out, the darks' saturation up
            Some(Grade {
                curves: Curves {
                    hue_hue: vec![(0.0, 0.5), (0.2, 0.5), (0.33, 0.7), (0.5, 0.5), (1.0, 0.5)],
                    hue_sat: vec![(0.0, 0.1), (0.08, 0.5), (1.0, 0.5)],
                    lum_sat: vec![(0.0, 0.5), (0.5, 0.5), (1.0, 0.5)],
                    ..Default::default()
                },
                ..Default::default()
            }),
        ),
    ];
    // the grade limited to the blue bars, the matte shown, and limited to an ellipse
    let warm = Grade { offset: Wheel { r: 0.35, g: 0.05, b: -0.2, master: 0.0 }, contrast: 0.2, ..Default::default() };
    let ellipse = Mask::new(MaskShape::Ellipse);
    let mut cases = cases;
    cases.push(("limit-range", vec![], None, Some(Grade { limit: Limit::around([0.0, 0.0, 1.0]), ..warm.clone() })));
    cases.push((
        "limit-range-matte",
        vec![],
        None,
        Some(Grade {
            limit: match Limit::around([0.0, 0.0, 1.0]) {
                Limit::Range { hue, sat, lum, soft, invert, .. } => {
                    Limit::Range { hue, sat, lum, soft, invert, show: true }
                }
                l => l,
            },
            ..warm.clone()
        }),
    ));
    cases.push((
        "limit-mask",
        vec![],
        None,
        Some(Grade { limit: Limit::Mask { mask: ellipse.id, invert: false, show: false }, ..warm.clone() }),
    ));
    MASK.with(|m| *m.borrow_mut() = Some(ellipse));
    // with a green-screen clip: it over the first, keyed in three ways
    let green = args.get(3).cloned();
    let key = |despill: f32, wrap: f32, black: f32, white: f32, view: KeyView| Keyer::Chroma {
        color: 0x14C04A,
        similarity: 0.12,
        smoothness: 0.05,
        spill: despill,
        wrap,
        clip_black: black,
        clip_white: white,
        view,
    };
    if green.is_some() {
        // (the same two layers with a key that cuts nothing: what the keys' own cost is measured against)
        cases.push(("two-layers", vec![], Some(Keyer::Luma { low: 0.0, high: 1.0, softness: 0.0 }), None));
        cases.push(("key", vec![], Some(key(0.0, 0.0, 0.0, 1.0, KeyView::Result)), None));
        cases.push(("key-despill-wrap", vec![], Some(key(0.8, 0.8, 0.1, 0.9, KeyView::Result)), None));
        cases.push(("key-matte", vec![], Some(key(0.0, 0.0, 0.0, 1.0, KeyView::Matte)), None));
    }
    let mut base = 0.0f64;
    for (name, effects, key, grade) in cases {
        let mut project = Project::new("", (1920, 1080), 30);
        let mut seq = project.first_mut();
        let media = seq.add_media(Media::from_file(std::path::Path::new(&args[1])).expect("a video"));
        let id = seq.append(media).unwrap();
        if let Some(c) = seq.clip_mut(id) {
            c.effects = effects;
            if let Some(Limit::Mask { .. }) = grade.as_ref().map(|g| &g.limit) {
                c.masks = MASK.with(|m| m.borrow().clone()).into_iter().collect();
            }
            c.grade = grade;
        }
        if let (Some(g), Some(_)) = (&green, &key) {
            let m = seq.add_media(Media::from_file(std::path::Path::new(g)).expect("a video"));
            let over = seq.place(m, 0, None).unwrap();
            if let Some(c) = seq.clip_mut(over) {
                c.key = key;
            }
        }
        let mut r = SequenceRenderer::new(seq.view()).unwrap();
        r.set_show_views(true);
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
        if name == "off" || name == "two-layers" {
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
