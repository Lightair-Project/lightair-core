//! Lightair's side of the export, proxy and GIF rows: `lightair-render`'s export writer (the
//! GPU's last pass into the encoder's own buffers, `lightair-encode`'s encoders and writers)
//! and its proxy maker, called in this process.
//!
//! The export rows time what FFmpeg's rows time: the same generated frames (uploaded to the GPU
//! once, as the renderer's frames are there already) encoded and written; the frame producer
//! isn't counted. Quality is VMAF against the source frames, and against FFmpeg's export (today's
//! command line) re-run at the bitrate Lightair's file came out at.

use std::io::Write;
use std::path::Path;
use std::sync::{Arc, Once};
use std::time::Instant;

use lightair_render::export_sink::{Writer, wgpu};
use lightair_render::exporter::{Container, ExportSettings, PRESETS, Rate, VideoCodec};

use crate::lightair::Res;
use crate::paths::{av, run_ff, s, size_mb, work_dir};
use crate::proc::{self, Meas, self_cpu_ms, self_rss_mb};

fn e<T: std::fmt::Display>(x: T) -> String {
    x.to_string()
}

fn setup() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        lightair_render::media::set_backend(Arc::new(lightair_render::native::Chain::default()));
        let _ = lightair_render::shared_gpu();
    });
}

const W: u32 = 1920;
const H: u32 = 1080;
/// Frames encoded (the generated 30 frames, cycled), as FFmpeg's rows do.
const TOTAL: u64 = 90;

/// The generated test frames as RGBA textures on the GPU.
fn frames() -> Res<(Arc<Vec<u8>>, Vec<wgpu::Texture>)> {
    let rgba = crate::paths::gen_frames("rgba", &format!("{W}x{H}"), 30).map_err(e)?;
    let gpu = lightair_render::shared_gpu()?;
    let per = (W * H * 4) as usize;
    let textures = rgba
        .chunks_exact(per)
        .map(|f| {
            let t = gpu.device.create_texture(&wgpu::TextureDescriptor {
                label: Some("bench-frame"),
                size: wgpu::Extent3d { width: W, height: H, depth_or_array_layers: 1 },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba8Unorm,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
            });
            gpu.queue.write_texture(
                t.as_image_copy(),
                f,
                wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(4 * W), rows_per_image: Some(H) },
                wgpu::Extent3d { width: W, height: H, depth_or_array_layers: 1 },
            );
            t
        })
        .collect();
    let _ = gpu.device.poll(wgpu::PollType::wait_indefinitely());
    Ok((Arc::new(rgba), textures))
}

/// Encodes `textures` (cycled to `total`) as `settings` say into `out`.
fn encode(
    settings: &ExportSettings,
    size: (u32, u32),
    fps: u32,
    textures: &[wgpu::Texture],
    total: u64,
    out: &Path,
) -> Res<Meas> {
    let _ = std::fs::remove_file(out);
    let (cpu0, t0) = (self_cpu_ms(), Instant::now());
    let mut w = Writer::open(settings, size, (fps, 1), out, 2.0, None, Vec::new())?;
    for i in 0..total {
        w.picture(&textures[i as usize % textures.len()], i, false)?;
    }
    w.finish()?;
    Ok(Meas {
        wall_ms: t0.elapsed().as_secs_f64() * 1000.0,
        cpu_ms: self_cpu_ms() - cpu0,
        rss_mb: self_rss_mb(),
        work: Some(total as f64),
        note: String::new(),
    })
}

/// The first 30 frames of `path` as 8-bit 4:2:0 as they're coded (no change of matrix), into a
/// raw file.
fn raw_yuv(path: &Path, out: &Path) -> Res<()> {
    let (_, d) = run_ff(
        av(&[
            "-i",
            &s(path),
            "-vf",
            "scale=flags=accurate_rnd,format=yuv420p",
            "-frames:v",
            "30",
            "-f",
            "rawvideo",
            "-",
        ]),
        proc::Options { keep_stdout: true, feed: None },
    )
    .map_err(e)?;
    std::fs::write(out, d.stdout).map_err(e)
}

/// The generated RGBA frames as 8-bit 4:2:0 with `matrix` (limited range), into a raw file.
fn reference_yuv(rgba: &Arc<Vec<u8>>, matrix: &str, out: &Path) -> Res<()> {
    let frames = rgba.clone();
    let (_, d) = run_ff(
        av(&[
            "-f",
            "rawvideo",
            "-pix_fmt",
            "rgba",
            "-s",
            &format!("{W}x{H}"),
            "-i",
            "-",
            "-vf",
            &format!("scale=out_color_matrix={matrix}:out_range=tv:flags=accurate_rnd+full_chroma_int,format=yuv420p"),
            "-f",
            "rawvideo",
            "-",
        ]),
        proc::Options {
            keep_stdout: true,
            feed: Some(Box::new(move |w: &mut dyn Write| {
                let _ = w.write_all(&frames);
            })),
        },
    )
    .map_err(e)?;
    std::fs::write(out, d.stdout).map_err(e)
}

/// VMAF of a file's first 30 frames against the generated source frames.
fn vmaf_of(path: &Path, reference: &Path) -> Option<f64> {
    let dis = work_dir().join("export_lightair_dis.yuv");
    raw_yuv(path, &dis).ok()?;
    let json = work_dir().join("export_lightair_vmaf.json");
    let ok = std::process::Command::new("vmaf")
        .args(["--reference", &s(reference), "--distorted", &s(&dis), "--width", &W.to_string()])
        .args(["--height", &H.to_string(), "--pixel_format", "420", "--bitdepth", "8"])
        .args(["--model", "version=vmaf_v0.6.1", "--threads", "4", "--json", "--output", &s(&json)])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    let v = ok
        .then(|| std::fs::read(&json).ok())
        .flatten()
        .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
        .and_then(|j| j["pooled_metrics"]["vmaf"]["mean"].as_f64());
    let _ = std::fs::remove_file(json);
    let _ = std::fs::remove_file(dis);
    v
}

/// FFmpeg's export of the same frames with today's encoder arguments at `kbps`.
fn ffmpeg_at(rgba: Arc<Vec<u8>>, vargs: &[&str], kbps: u32, out: &Path) -> Res<Meas> {
    let mut a = av(&["-y", "-f", "rawvideo", "-pix_fmt", "rgba", "-s", &format!("{W}x{H}"), "-r", "30", "-i", "-"]);
    a.extend(av(vargs));
    a.extend(av(&["-b:v", &format!("{kbps}k"), "-an", "-movflags", "+faststart", &s(out)]));
    let per = (W * H * 4) as usize;
    let feed = move |w: &mut dyn Write| {
        for i in 0..TOTAL as usize {
            let n = i % (rgba.len() / per);
            if w.write_all(&rgba[n * per..(n + 1) * per]).is_err() {
                break;
            }
        }
    };
    let (m, _) = run_ff(a, proc::Options { keep_stdout: false, feed: Some(Box::new(feed)) }).map_err(e)?;
    Ok(m)
}

fn probe_note(path: &Path) -> String {
    let out = std::process::Command::new("ffprobe")
        .args(["-v", "error", "-select_streams", "v:0", "-show_entries"])
        .arg("stream=profile,pix_fmt,color_space,color_transfer,color_primaries,color_range")
        .args(["-of", "default=nw=1:nk=1"])
        .arg(path)
        .output();
    out.map(|o| String::from_utf8_lossy(&o.stdout).split_whitespace().collect::<Vec<_>>().join(" ")).unwrap_or_default()
}

/// Lightair's export of the generated frames with the preset FFmpeg's row uses.
pub fn export_meas(preset: &str, out: &Path) -> Res<Meas> {
    setup();
    let (rgba, textures) = frames()?;
    let quiet = |p: ExportSettings| ExportSettings { audio: None, size: None, fps: None, ..p };
    // (settings, today's encoder arguments without their quality)
    let (settings, today): (ExportSettings, Vec<&str>) = match preset {
        "H.264" => (
            quiet(PRESETS[0].2),
            vec!["-c:v", "h264_videotoolbox", "-pix_fmt", "yuv420p", "-profile:v", "high", "-g", "60"],
        ),
        "HEVC Main10" => (
            ExportSettings { video: VideoCodec::Hevc, ten_bit: true, rate: Rate::Quality(70), ..quiet(PRESETS[0].2) },
            vec!["-c:v", "hevc_videotoolbox", "-pix_fmt", "p010le", "-tag:v", "hvc1", "-g", "60"],
        ),
        "ProRes 422 HQ" => (
            ExportSettings { container: Container::Mov, ..quiet(PRESETS[4].2) },
            vec!["-c:v", "prores_videotoolbox", "-profile:v", "3", "-pix_fmt", "p210le"],
        ),
        p => return Err(format!("no Lightair preset for {p}")),
    };
    let mut m = encode(&settings, (W, H), 30, &textures, TOTAL, out)?;
    // quality: each file against the source frames in its own coding (Lightair's are BT.709 and
    // tagged; FFmpeg's today are BT.601, untagged), and FFmpeg's export at the same bitrate
    let reference = work_dir().join("export_lightair_ref.yuv");
    reference_yuv(&rgba, "bt709", &reference)?;
    let reference601 = work_dir().join("export_ffmpeg_ref.yuv");
    std::fs::write(&reference601, crate::paths::gen_frames("yuv420p", &format!("{W}x{H}"), 30).map_err(e)?)
        .map_err(e)?;
    let mb = size_mb(out);
    let kbps = (mb * 8000.0 / (TOTAL as f64 / 30.0)).round() as u32;
    let ours = vmaf_of(out, &reference);
    let matched = if preset.starts_with("ProRes") {
        None
    } else {
        let ff = work_dir()
            .join(format!("export_ffmpeg_matched.{}", if preset.starts_with("ProRes") { "mov" } else { "mp4" }));
        let r =
            ffmpeg_at(rgba, &today, kbps, &ff).ok().map(|fm| (size_mb(&ff), vmaf_of(&ff, &reference601), fm.wall_ms));
        let _ = std::fs::remove_file(&ff);
        r
    };
    let _ = std::fs::remove_file(&reference);
    let _ = std::fs::remove_file(&reference601);
    let vm = |v: Option<f64>| v.map_or("VMAF unavailable".to_string(), |v| format!("VMAF {v:.2}"));
    m.note = format!("fps; {mb:.1} MB, {}; {}", vm(ours), probe_note(out));
    if let Some((fmb, fv, _)) = matched {
        m.note.push_str(&format!("; FFmpeg today at the same bitrate ({kbps} kb/s): {fmb:.1} MB, {}", vm(fv)));
    }
    m.note.push_str("; frame producer not counted");
    Ok(m)
}

/// Lightair's proxy of `path` (HEVC fitted in 1080p, a keyframe every half second).
pub fn proxy_meas(path: &Path, out: &Path) -> Res<Meas> {
    setup();
    let _ = std::fs::remove_file(out);
    lightair_media::reader::set_cache_limits(0, 0);
    lightair_media::reader::set_cache_limits(512 << 20, 64);
    let duration = lightair_render::media::probe(path).map_err(e)?.duration_ms;
    let (cpu0, t0) = (self_cpu_ms(), Instant::now());
    // (no fallback: FFmpeg's proxy would be timed instead)
    lightair_render::proxy::make_proxy_native(path, out, duration, |_| true).map_err(e)?;
    let wall = t0.elapsed().as_secs_f64() * 1000.0;
    let cpu = self_cpu_ms() - cpu0;
    let frames = std::process::Command::new("ffprobe")
        .args(["-v", "error", "-select_streams", "v:0", "-show_entries", "stream=nb_frames", "-of", "csv=p=0"])
        .arg(out)
        .output()
        .ok()
        .and_then(|o| String::from_utf8_lossy(&o.stdout).trim().parse::<f64>().ok());
    Ok(Meas {
        wall_ms: wall,
        cpu_ms: cpu,
        rss_mb: self_rss_mb(),
        work: frames,
        note: format!("{:.1} MB; {}", size_mb(out), probe_note(out)),
    })
}

/// The first frame of a GIF as RGBA at its own size.
fn gif_first(path: &Path) -> Res<Vec<u8>> {
    let (_, d) = run_ff(
        av(&["-i", &s(path), "-frames:v", "1", "-f", "rawvideo", "-pix_fmt", "rgba", "-"]),
        proc::Options { keep_stdout: true, feed: None },
    )
    .map_err(e)?;
    Ok(d.stdout)
}

/// An RGBA picture scaled to `to` by Lanczos-3 in linear light (sRGB decoded, filtered,
/// encoded again): a second reference for a scaled GIF.
fn scale_linear(rgba: &[u8], from: (usize, usize), to: (usize, usize)) -> Vec<u8> {
    fn lin(v: u8) -> f32 {
        let c = v as f32 / 255.0;
        if c <= 0.04045 { c / 12.92 } else { ((c + 0.055) / 1.055).powf(2.4) }
    }
    fn enc(l: f32) -> u8 {
        let l = l.clamp(0.0, 1.0);
        let c = if l <= 0.003_130_8 { l * 12.92 } else { 1.055 * l.powf(1.0 / 2.4) - 0.055 };
        (c * 255.0).round() as u8
    }
    fn lanczos(x: f32) -> f32 {
        if x.abs() < 1e-6 {
            return 1.0;
        }
        if x.abs() >= 3.0 {
            return 0.0;
        }
        let px = std::f32::consts::PI * x;
        3.0 * px.sin() * (px / 3.0).sin() / (px * px)
    }
    // per output position: the source taps and their weights
    fn taps(n_in: usize, n_out: usize) -> Vec<Vec<(usize, f32)>> {
        let k = n_in as f32 / n_out as f32;
        let support = 3.0 * k.max(1.0);
        (0..n_out)
            .map(|o| {
                let c = (o as f32 + 0.5) * k - 0.5;
                let (lo, hi) = ((c - support).floor() as i64, (c + support).ceil() as i64);
                let mut t: Vec<(usize, f32)> = (lo..=hi)
                    .map(|i| (i.clamp(0, n_in as i64 - 1) as usize, lanczos((i as f32 - c) / k.max(1.0))))
                    .filter(|(_, w)| *w != 0.0)
                    .collect();
                let sum: f32 = t.iter().map(|(_, w)| w).sum();
                t.iter_mut().for_each(|(_, w)| *w /= sum);
                t
            })
            .collect()
    }
    let ((w0, h0), (w1, h1)) = (from, to);
    let table: Vec<f32> = (0..=255u8).map(lin).collect();
    let src: Vec<f32> = rgba.iter().map(|v| table[*v as usize]).collect();
    let (tx, ty) = (taps(w0, w1), taps(h0, h1));
    let mut mid = vec![0f32; w1 * h0 * 4];
    for y in 0..h0 {
        for (x, t) in tx.iter().enumerate() {
            for c in 0..4 {
                mid[(y * w1 + x) * 4 + c] = t.iter().map(|(i, w)| src[(y * w0 + i) * 4 + c] * w).sum();
            }
        }
    }
    let mut out = vec![0u8; w1 * h1 * 4];
    for (y, t) in ty.iter().enumerate() {
        for x in 0..w1 {
            for c in 0..4 {
                let v: f32 = t.iter().map(|(i, w)| mid[(i * w1 + x) * 4 + c] * w).sum();
                out[(y * w1 + x) * 4 + c] = if c == 3 { (v.clamp(0.0, 1.0) * 255.0).round() as u8 } else { enc(v) };
            }
        }
    }
    out
}

/// Lightair's GIF of the generated frames: 15 fps, 960 wide (what FFmpeg's row makes).
///
/// Quality is judged two ways: the scaled GIF's first frame against the source scaled by Lanczos
/// in gamma-encoded RGB, as FFmpeg's row is judged (the first SSIM in the note, what the verdict
/// compares; against a Lanczos reference scaled in linear light too, for information); and, for
/// the palette and dither alone, a GIF at the source's own size (no scaling) from Lightair and
/// from today's FFmpeg graph, each against the source frame. The export's pass scales down by
/// averaging over each output pixel's footprint in gamma-encoded values, which is what the scaled
/// numbers measure besides the palette.
pub fn gif_meas(out: &Path) -> Res<Meas> {
    setup();
    let (rgba, textures) = frames()?;
    let settings = ExportSettings { size: Some((W, H)), ..PRESETS[11].2 };
    let size = settings.size_for((W, H));
    let (sw, sh) = (size.0 as usize, size.1 as usize);
    // the row's 30 frames at 30 fps become 15 at 15 fps (every other one)
    let half: Vec<wgpu::Texture> = textures.iter().step_by(2).cloned().collect();
    let count = (TOTAL / 3 / 2).max(1);
    let mut m = encode(&settings, size, 15, &half, count, out)?;
    let first = &rgba[..(W * H * 4) as usize];
    let gif0 = gif_first(out)?;
    // the scaled GIF against the source scaled in linear light, and in gamma-encoded RGB
    let linear = scale_linear(first, (W as usize, H as usize), (sw, sh));
    let first_arc = Arc::new(first.to_vec());
    let (_, gamma) = run_ff(
        av(&[
            "-f",
            "rawvideo",
            "-pix_fmt",
            "rgba",
            "-s",
            &format!("{W}x{H}"),
            "-i",
            "-",
            "-frames:v",
            "1",
            "-vf",
            &format!("scale={sw}:{sh}:flags=lanczos"),
            "-f",
            "rawvideo",
            "-pix_fmt",
            "rgba",
            "-",
        ]),
        proc::Options {
            keep_stdout: true,
            feed: Some(Box::new(move |w: &mut dyn Write| {
                let _ = w.write_all(&first_arc);
            })),
        },
    )
    .map_err(e)?;
    // palette and dither alone: both at the source's size, against the source frame
    let full = out.with_file_name("export_lightair_fullsize.gif");
    encode(&settings, (W, H), 15, &half, count, &full)?;
    let ours_full = gif_first(&full)?;
    let ff_full = out.with_file_name("export_ffmpeg_fullsize.gif");
    let frames30 = rgba.clone();
    run_ff(
        av(&[
            "-y",
            "-f",
            "rawvideo",
            "-pix_fmt",
            "rgba",
            "-s",
            &format!("{W}x{H}"),
            "-r",
            "30",
            "-i",
            "-",
            "-filter_complex",
            "[0:v]fps=15,split[a][b];[a]palettegen=stats_mode=diff[p];[b][p]paletteuse=dither=bayer:bayer_scale=4",
            "-loop",
            "0",
            &s(&ff_full),
        ]),
        proc::Options {
            keep_stdout: false,
            feed: Some(Box::new(move |w: &mut dyn Write| {
                let _ = w.write_all(&frames30);
            })),
        },
    )
    .map_err(e)?;
    let theirs_full = gif_first(&ff_full)?;
    let (fw, fh) = (W as usize, H as usize);
    m.note = format!(
        "{:.2} MB; first frame PSNR {:.1} dB, SSIM {:.3} against the source scaled by Lanczos in gamma-encoded \
         RGB, as FFmpeg's row is judged ({:.3} against it scaled by Lanczos in linear light); at the source's size \
         (palette and dither alone) Lightair SSIM {:.3}, PSNR {:.1} dB ({:.2} MB) against today's FFmpeg graph \
         {:.3}, {:.1} dB ({:.2} MB)",
        size_mb(out),
        crate::metrics::psnr(&gif0, &gamma.stdout),
        crate::metrics::ssim_rgba(&gif0, &gamma.stdout, sw, sh),
        crate::metrics::ssim_rgba(&gif0, &linear, sw, sh),
        crate::metrics::ssim_rgba(&ours_full, first, fw, fh),
        crate::metrics::psnr(&ours_full, first),
        size_mb(&full),
        crate::metrics::ssim_rgba(&theirs_full, first, fw, fh),
        crate::metrics::psnr(&theirs_full, first),
        size_mb(&ff_full),
    );
    let _ = std::fs::remove_file(full);
    let _ = std::fs::remove_file(ff_full);
    Ok(m)
}
