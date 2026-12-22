//! What mip chains cost, and what they do to a fine pattern, on this machine's GPU:
//! `cargo run --release --example mip_cost -- <out folder>` (run it again with `LIGHTAIR_MIPS=0`
//! for the bilinear sample). Draws a zone plate as a 4K picture in a quarter-size tile and as a
//! 1080p picture in a 640×360 corner, prints the time per frame and writes the frames as PPMs.

use lightair_render::compose::{Compositor, Layer, Pixels};
use lightair_render::sequence::{BlendMode, Filter};

fn zone_plate(w: u32, h: u32) -> Vec<u8> {
    let mut v = Vec::with_capacity((w * h * 4) as usize);
    for y in 0..h {
        for x in 0..w {
            let (dx, dy) = (x as f32 - w as f32 / 2.0, y as f32 - h as f32 / 2.0);
            let r2 = (dx * dx + dy * dy) * 0.0006 * (1920.0 / w as f32).powi(2);
            let g = (0.5 + 0.5 * r2.cos() * 255.0 / 255.0).clamp(0.0, 1.0);
            let b = (255.0 * g) as u8;
            v.extend_from_slice(&[b, b, b, 255]);
        }
    }
    v
}

fn layer(rgba: &[u8], size: (u32, u32), at: (f32, f32), draw: (f32, f32)) -> Layer<'_> {
    Layer {
        pixels: Pixels::Rgba(rgba),
        size,
        center: at,
        draw,
        rotation: 0.0,
        opacity: 1.0,
        premultiplied: false,
        filter: Filter::default(),
        masks: &[],
        effects: &[],
        time: 0.0,
        uv: (0.0, 0.0, 1.0, 1.0),
        uv_turn: 0.0,
        cut: None,
        tilt: (0.0, 0.0),
        keep: None,
        bounds: None,
        blend: BlendMode::default(),
        key: None,
        mask: None,
        cam_bg: None,
        unpremultiply: Default::default(),
        linear: false,
        grade: None,
        curves: None,
        looks: None,
    }
}

fn main() {
    let out = std::env::args().nth(1).unwrap_or_else(|| ".".into());
    let gpu = lightair_render::compose::shared_gpu().expect("no GPU");
    #[allow(clippy::type_complexity)]
    let cases: [(&str, (u32, u32), (f32, f32)); 3] = [
        ("4k_full", (3840, 2160), (1920.0, 1080.0)),
        ("4k_tile", (3840, 2160), (960.0, 540.0)),
        ("1080p_corner", (1920, 1080), (640.0, 360.0)),
    ];
    let mips = std::env::var("LIGHTAIR_MIPS").map_or("on", |v| if v == "0" { "off" } else { "on" });
    for (name, src, tile) in cases {
        let rgba = zone_plate(src.0, src.1);
        let mut c = Compositor::new_linear((1920, 1080), false).expect("compositor");
        let at = (1920.0 - tile.0 / 2.0, 1080.0 - tile.1 / 2.0);
        let at = if tile.0 >= 1920.0 { (960.0, 540.0) } else { at };
        let l = [layer(&rgba, src, at, tile)];
        let _ = c.layers(&l);
        c.keep_on_gpu(true);
        let wait = || {
            let _ = gpu.device.poll(wgpu::PollType::wait_indefinitely());
        };
        for _ in 0..5 {
            c.layers(&l);
        }
        wait();
        let n = 100;
        let t = std::time::Instant::now();
        for _ in 0..n {
            c.layers(&l);
            wait();
        }
        let ms = t.elapsed().as_secs_f64() * 1000.0 / n as f64;
        c.keep_on_gpu(false);
        let px = c.layers(&l);
        let mut ppm = b"P6\n1920 1080\n255\n".to_vec();
        for p in px.as_chunks::<4>().0 {
            ppm.extend_from_slice(&p[..3]);
        }
        std::fs::write(format!("{out}/{name}_{mips}.ppm"), ppm).unwrap();
        println!("{name} mips {mips}: {ms:.2} ms per frame (draw, upload and GPU wait)");
    }
}
