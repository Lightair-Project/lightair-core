//! How fast an export is made: a measurement, not a test. Needs a GPU. (The comparison with
//! other tools is `cargo xtask media-bench`'s.)
//!
//! `LIGHTAIR_EXPORT_PROFILE=1 cargo run -p lightair-render --features export --release --example
//! export_speed -- <source> <seconds> <plain|fx> <preset> <native|ceiling|proxy> <out>`
//!
//! `preset` is a preset's name (`Standard`, `YouTube`, `Small file`, `ProRes 422 HQ`, …) or
//! `HEVC 10` (Small file at 10 bits). `fx`: the source cut in two with a crossfade, a look on
//! the first half, a vignette on the second, a title and a lower third over it all. Prints one
//! line: the export's wall time and this process's CPU time.
//! `ceiling` times the encoder alone: 16 of the frames, drawn first, encoded over and over.
//! `proxy` times a proxy of the whole source.

#[cfg(feature = "export")]
fn main() {
    use std::time::Instant;

    use lightair_render::exporter::{ExportSettings, PRESETS, VideoCodec};
    use lightair_render::seqrender::SequenceRenderer;
    use lightair_render::sequence::{
        ClipEffect, Content, Filter, Media, Project, ShapeKind, ShapeStyle, TextStyle, Transition, TransitionKind,
    };

    let args: Vec<String> = std::env::args().collect();
    if args.len() < 7 {
        eprintln!("export_speed <source> <seconds> <plain|fx> <preset> <native|ceiling|proxy> <out>");
        std::process::exit(2);
    }
    let (src, secs, kind, preset, way, out) = (&args[1], &args[2], &args[3], &args[4], &args[5], &args[6]);
    let secs: u64 = secs.parse().expect("seconds");

    let media = Media::from_file(std::path::Path::new(src)).expect("the source");
    let size = (media.width.max(2), media.height.max(2));
    let fps = lightair_render::media::probe(std::path::Path::new(src)).expect("a video").fps.max(1.0).round() as u32;
    let mut p = Project::new("", size, fps);
    let mut s = p.first_mut();
    let m = s.add_media(media);
    let len = secs * 1000;
    if kind == "fx" {
        let a = s.append(m).expect("a clip");
        let half = len / 2;
        if let Some(c) = s.clip_mut(a) {
            c.out_ms = half;
            c.filter = Filter::PRESETS.iter().find(|(n, _)| *n == "Vivid").map(|f| f.1).unwrap_or(c.filter);
        }
        let b = s.append(m).expect("a second clip");
        if let Some(c) = s.clip_mut(b) {
            c.in_ms = half;
            c.out_ms = len;
            c.transition = Some(Transition { kind: TransitionKind::Crossfade, duration_ms: 1000 });
            c.effects.push(ClipEffect::new("fx.vignette", Default::default()));
        }
        s.place_content(Content::Text(TextStyle::title("Lightair export speed")), 0, len);
        s.place_content(
            Content::Shape(ShapeStyle {
                shape: ShapeKind::Rectangle,
                width: size.0 as f32 * 0.6,
                height: size.1 as f32 * 0.12,
                fill: Some((0x0E7C86, 0.8)),
                stroke: None,
                radius: 12.0,
            }),
            0,
            len,
        );
    } else {
        let a = s.append(m).expect("a clip");
        if let Some(c) = s.clip_mut(a) {
            c.out_ms = len;
        }
    }
    let settings: ExportSettings = match preset.as_str() {
        "HEVC 10" => ExportSettings {
            ten_bit: true,
            ..PRESETS.iter().find(|(n, _, _)| *n == "Small file").expect("Small file").2
        },
        // `<preset>@<quality>`: a preset at another quality
        name if name.contains('@') => {
            let (n, q) = name.split_once('@').expect("@");
            let base = if n == "HEVC 10" {
                ExportSettings {
                    ten_bit: true,
                    ..PRESETS.iter().find(|(n, _, _)| *n == "Small file").expect("Small file").2
                }
            } else {
                PRESETS.iter().find(|(p, _, _)| *p == n).unwrap_or_else(|| panic!("no preset {n}")).2
            };
            ExportSettings { rate: lightair_render::exporter::Rate::Quality(q.parse().expect("a quality")), ..base }
        }
        name => PRESETS.iter().find(|(n, _, _)| *n == name).unwrap_or_else(|| panic!("no preset {name}")).2,
    };
    assert!(settings.video != VideoCodec::Gif || settings.fps.is_some());
    let mut r = SequenceRenderer::new(p.first()).expect("a renderer");
    // the app's renderer has drawn before an export starts
    let _ = r.frame(0);
    let _ = std::fs::remove_file(out);
    // `ceiling`: the encoder alone, fed 16 of the sequence's frames (on the GPU already) over and
    // over for as many pictures, no sound: what the encoder can do here and now
    let ceiling = way == "ceiling";
    let held: Vec<lightair_render::export_sink::wgpu::Texture> = if ceiling {
        let gpu = lightair_render::shared_gpu().expect("a GPU");
        let step = 1000 / fps as u64;
        (0..16u64)
            .map(|i| {
                let rgba = r.frame(i * step);
                let (w, h) = r.out_size();
                use lightair_render::export_sink::wgpu;
                let t = gpu.device.create_texture(&wgpu::TextureDescriptor {
                    label: Some("held-frame"),
                    size: wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format: wgpu::TextureFormat::Rgba8Unorm,
                    usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                    view_formats: &[],
                });
                gpu.queue.write_texture(
                    t.as_image_copy(),
                    &rgba,
                    wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(4 * w), rows_per_image: Some(h) },
                    wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
                );
                t
            })
            .collect()
    } else {
        Vec::new()
    };
    let cpu0 = cpu_s();
    let t0 = Instant::now();
    let written = if way == "proxy" {
        // a proxy of the whole source (its own length; `seconds` is ignored)
        let duration = lightair_render::media::probe(std::path::Path::new(src)).expect("a video").duration_ms;
        let (from, to) = (std::path::Path::new(src), std::path::Path::new(out));
        lightair_render::proxy::make_proxy(from, to, duration, |_| true).expect("the proxy");
        to.to_path_buf()
    } else if ceiling {
        let settings = ExportSettings { audio: None, ..settings };
        let rate = lightair_render::export_sink::rate_of(fps as f64);
        let mut w = lightair_render::export_sink::Writer::open(
            &settings,
            settings.size_for(size),
            rate,
            std::path::Path::new(out),
            2.0,
            None,
            Vec::new(),
        )
        .expect("the writer");
        for i in 0..secs * fps as u64 {
            w.picture(&held[i as usize % held.len()], i, false).expect("a picture");
        }
        let t = w.finish_timed().expect("finished");
        eprintln!("ceiling: {t:?}");
        std::path::PathBuf::from(out)
    } else {
        // `EXPORT_SPEED_CANCEL=<fraction>`: cancelled once that much is done (what's left of the
        // file is printed); `EXPORT_SPEED_MF=1`: Media Foundation's encoders only (Windows)
        #[cfg(windows)]
        if std::env::var_os("EXPORT_SPEED_MF").is_some() {
            lightair_encode::windows::set_encoder_api(lightair_encode::windows::EncoderApi::MediaFoundation);
        }
        let cancel_at = std::env::var("EXPORT_SPEED_CANCEL").ok().and_then(|v| v.parse::<f32>().ok());
        let result =
            r.export_with(std::path::Path::new(out), &settings, (0, len), |done| cancel_at.is_none_or(|at| done < at));
        if cancel_at.is_some() {
            println!("cancelled: {result:?}; the file is there: {}", std::path::Path::new(out).exists());
            return;
        }
        result.expect("the export")
    };
    let wall = t0.elapsed().as_secs_f64();
    let cpu = cpu_s() - cpu0;
    let bytes = std::fs::metadata(&written).map(|m| m.len()).unwrap_or(0);
    println!(
        "{way} {kind} {preset} {}x{}@{fps} {secs}s: {wall:.3} s, cpu {cpu:.3} s, {:.1} MB",
        size.0,
        size.1,
        bytes as f64 / 1e6
    );
}

/// This process's CPU time (user and kernel), seconds; Windows keeps no total for children.
#[cfg(all(feature = "export", windows))]
fn cpu_s() -> f64 {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentProcess() -> isize;
        fn GetProcessTimes(
            process: isize,
            created: *mut u64,
            exited: *mut u64,
            kernel: *mut u64,
            user: *mut u64,
        ) -> i32;
    }
    let (mut created, mut exited, mut kernel, mut user) = (0u64, 0u64, 0u64, 0u64);
    // SAFETY: the current process's pseudo-handle, four FILETIMEs (100 ns units) to fill
    let ok = unsafe { GetProcessTimes(GetCurrentProcess(), &mut created, &mut exited, &mut kernel, &mut user) };
    if ok == 0 { 0.0 } else { (kernel + user) as f64 / 1e7 }
}

/// This process's CPU time and its waited-for children's, seconds.
#[cfg(all(feature = "export", not(windows)))]
fn cpu_s() -> f64 {
    #[repr(C)]
    #[derive(Default)]
    struct TimeVal {
        sec: i64,
        usec: i32,
        _pad: i32,
    }
    #[repr(C)]
    #[derive(Default)]
    struct Usage {
        user: TimeVal,
        system: TimeVal,
        _rest: [i64; 14],
    }
    unsafe extern "C" {
        fn getrusage(who: i32, usage: *mut Usage) -> i32;
    }
    let mut total = 0.0;
    for who in [0, -1] {
        let mut u = Usage::default();
        // SAFETY: a valid struct rusage (macOS layout) to fill
        if unsafe { getrusage(who, &mut u) } == 0 {
            total += u.user.sec as f64 + u.user.usec as f64 / 1e6 + u.system.sec as f64 + u.system.usec as f64 / 1e6;
        }
    }
    total
}

#[cfg(not(feature = "export"))]
fn main() {
    eprintln!("export_speed needs the export feature");
}
