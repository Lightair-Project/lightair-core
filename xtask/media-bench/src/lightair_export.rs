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
use crate::paths::video::{gif_quality, gif_references, scale_linear};
use crate::paths::{av, run_ff, s, size_mb, work_dir};
use crate::proc::{self, Meas, self_cpu_ms, self_rss_mb};

fn e<T: std::fmt::Display>(x: T) -> String {
    x.to_string()
}

fn setup() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        lightair_render::media::set_backend(Arc::new(lightair_render::native::NativeBackend));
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
    reference_yuv_at(rgba, (W, H), matrix, out)
}

/// RGBA frames of `size` as 8-bit 4:2:0 with `matrix` (limited range), into a raw file.
fn reference_yuv_at(rgba: &Arc<Vec<u8>>, size: (u32, u32), matrix: &str, out: &Path) -> Res<()> {
    let frames = rgba.clone();
    let (_, d) = run_ff(
        av(&[
            "-f",
            "rawvideo",
            "-pix_fmt",
            "rgba",
            "-s",
            &format!("{}x{}", size.0, size.1),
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
    quality_of(path, reference, (W, H)).map(|q| q.vmaf)
}

/// VMAF (0.6.1), PSNR of luma and SSIM of luma.
struct Quality {
    vmaf: f64,
    psnr: f64,
    ssim: f64,
}

impl std::fmt::Display for Quality {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "VMAF {:.2}, PSNR-Y {:.1} dB, SSIM-Y {:.4}", self.vmaf, self.psnr, self.ssim)
    }
}

/// A file's first 30 frames (of `size`) against a raw 4:2:0 reference.
fn quality_of(path: &Path, reference: &Path, size: (u32, u32)) -> Option<Quality> {
    let dis = work_dir().join("export_lightair_dis.yuv");
    raw_yuv(path, &dis).ok()?;
    let json = work_dir().join("export_lightair_vmaf.json");
    let ok = std::process::Command::new("vmaf")
        .args(["--reference", &s(reference), "--distorted", &s(&dis), "--width", &size.0.to_string()])
        .args(["--height", &size.1.to_string(), "--pixel_format", "420", "--bitdepth", "8"])
        .args(["--model", "version=vmaf_v0.6.1", "--feature", "psnr", "--feature", "float_ssim"])
        .args(["--threads", "4", "--json", "--output", &s(&json)])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    let j = ok
        .then(|| std::fs::read(&json).ok())
        .flatten()
        .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok());
    let _ = std::fs::remove_file(json);
    let _ = std::fs::remove_file(dis);
    let m = |k: &str| j.as_ref().and_then(|j| j["pooled_metrics"][k]["mean"].as_f64());
    Some(Quality { vmaf: m("vmaf")?, psnr: m("psnr_y")?, ssim: m("float_ssim")? })
}

/// Scaled exports, Lightair's and FFmpeg's today at the same bitrate, made from the generated
/// 1080p frames at 1280×720 and judged against the same references for both sides: the frames
/// scaled by Lanczos-3 in linear light (what the plan requires; the first figures), and by
/// FFmpeg's Lanczos in gamma-encoded RGB (its own scaler, in brackets), each coded as its file is
/// (BT.709 for Lightair's, BT.601 for FFmpeg's untagged ones).
fn scaled_note(
    settings: &ExportSettings,
    today: &[&str],
    rgba: &Arc<Vec<u8>>,
    textures: &[wgpu::Texture],
) -> Res<String> {
    const TO: (u32, u32) = (1280, 720);
    let wd = work_dir();
    let ours = wd.join("export_lightair_scaled.mp4");
    encode(&ExportSettings { size: Some(TO), ..*settings }, TO, 30, textures, TOTAL, &ours)?;
    let mb = size_mb(&ours);
    let kbps = (mb * 8000.0 / (TOTAL as f64 / 30.0)).round() as u32;
    let theirs = wd.join("export_ffmpeg_scaled.mp4");
    let mut args = today.to_vec();
    let fit = format!("scale={}:{}:flags=lanczos", TO.0, TO.1);
    args.extend(["-vf", &fit]);
    ffmpeg_at(rgba.clone(), &args, kbps, &theirs)?;
    // the references, RGBA then 4:2:0 in each side's matrix
    let linear = Arc::new(scale_linear(rgba, (W as usize, H as usize), (TO.0 as usize, TO.1 as usize)));
    let frames = rgba.clone();
    let (_, gamma) = run_ff(
        av(&["-f", "rawvideo", "-pix_fmt", "rgba", "-s", &format!("{W}x{H}"), "-i", "-", "-vf", &fit])
            .into_iter()
            .chain(av(&["-f", "rawvideo", "-pix_fmt", "rgba", "-"]))
            .collect(),
        proc::Options {
            keep_stdout: true,
            feed: Some(Box::new(move |w: &mut dyn Write| {
                let _ = w.write_all(&frames);
            })),
        },
    )
    .map_err(e)?;
    let gamma = Arc::new(gamma.stdout);
    let mut q = Vec::new();
    for (file, matrix) in [(&ours, "bt709"), (&theirs, "bt601")] {
        let mut pair = Vec::new();
        for reference in [&linear, &gamma] {
            let r = wd.join("export_scaled_ref.yuv");
            reference_yuv_at(reference, TO, matrix, &r)?;
            pair.push(quality_of(file, &r, TO));
            let _ = std::fs::remove_file(r);
        }
        q.push((size_mb(file), pair));
    }
    let _ = std::fs::remove_file(&ours);
    let _ = std::fs::remove_file(&theirs);
    let show = |(mb, p): &(f64, Vec<Option<Quality>>)| match (&p[0], &p[1]) {
        (Some(l), Some(g)) => format!("{mb:.1} MB, {l} ({g})"),
        _ => format!("{mb:.1} MB, VMAF unavailable"),
    };
    Ok(format!(
        "scaled to {}x{} ({kbps} kb/s), against the frames scaled by Lanczos-3 in linear light (by FFmpeg's \
         gamma-space Lanczos): Lightair {}; FFmpeg today {}",
        TO.0,
        TO.1,
        show(&q[0]),
        show(&q[1])
    ))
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
        let r = ffmpeg_at(rgba.clone(), &today, kbps, &ff)
            .ok()
            .map(|fm| (size_mb(&ff), vmaf_of(&ff, &reference601), fm.wall_ms));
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
    if !preset.starts_with("ProRes") {
        match scaled_note(&settings, &today, &rgba, &textures) {
            Ok(n) => m.note.push_str(&format!("; {n}")),
            Err(err) => m.note.push_str(&format!("; scaled export failed: {err}")),
        }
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
    lightair_render::proxy::make_proxy(path, out, duration, |_| true).map_err(e)?;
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

/// Lightair's GIF of the generated frames: 15 fps, 960 wide (what FFmpeg's row makes).
///
/// Quality as FFmpeg's row is judged (`paths::video::gif_quality`): the scaled GIF's first
/// frame against the source scaled by Lanczos-3 in linear light (and, printed beside it, by
/// FFmpeg's Lanczos in gamma-encoded RGB), and a GIF at the source's own size against the source
/// frame, where only the palette and dither count.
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
    let refs = gif_references(first, (W as usize, H as usize), (sw, sh)).map_err(e)?;
    // palette and dither alone: at the source's size
    let full = out.with_file_name("export_lightair_fullsize.gif");
    encode(&settings, (W, H), 15, &half, count, &full)?;
    let full0 = gif_first(&full)?;
    m.note = format!(
        "{:.2} MB; {}",
        size_mb(out),
        gif_quality(&gif0, &refs, &full0, first, (W as usize, H as usize), size_mb(&full))
    );
    let _ = std::fs::remove_file(full);
    Ok(m)
}
