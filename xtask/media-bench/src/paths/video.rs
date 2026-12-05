//! Video paths: demux, decode, playback, scrub, filmstrip, proxy, export, GIF, colour and
//! decode correctness.

use std::io::Write;
use std::sync::Arc;

use anyhow::Result;

use super::*;
use crate::colour_ref::{self, Signal, Spec};
use crate::lightair;
use crate::metrics;
use crate::table::Verdict;

fn today_scale(v: &VInfo) -> String {
    // the Editor's decode filter (`media.rs` scale_filter), at the clip's own size
    format!("fps={},scale={}:{}:flags=bicubic", v.fps, v.w, v.h)
}

fn fps_note(mut m: Meas, frames: u64, label: &str) -> Meas {
    m.work = Some(frames as f64);
    m.note = if label.is_empty() { "fps".into() } else { format!("fps; {label}") };
    m
}

pub fn demux(ctx: &Ctx, rows: &mut Vec<Row>) -> Result<()> {
    for name in ["h264_1080p30_bf.mp4", "h264_4k60_bf.mp4", "music.flac"].into_iter().take(ctx.n(3, 2)) {
        let Some(p) = file(name) else { continue };
        let mut r = Row::new("demux", "Demux: read every packet", name, "informational (no target)");
        let args = av(&["-i", &s(&p), "-map", "0", "-c", "copy", "-f", "null", "-"]);
        r.best = Cell::Meas(ff_median(&args, ctx.n(5, 3))?);
        r.today = Cell::Text("(not a path today)".into());
        r.set_lightair(lightair::demux_meas(&p));
        r.verdict = if r.lightair.meas().is_some() { Verdict::Info } else { Verdict::Pending };
        rows.push(r);
    }
    Ok(())
}

const DECODE_FILES: &[&str] = &[
    "h264_1080p30_bf.mp4",
    "h264_4k60_bf.mp4",
    "hevc_4k60_8bit.mp4",
    "hevc_4k60_10bit.mp4",
    "prores_422hq_1080p30.mov",
    "prores_422hq_4k60.mov",
    "av1_1080p30.mp4",
    "vp9_720p25.webm",
];

pub fn decode(ctx: &Ctx, rows: &mut Vec<Row>) -> Result<()> {
    for name in DECODE_FILES.iter().take(ctx.n(DECODE_FILES.len(), 3)) {
        let Some(p) = file(name) else { continue };
        let v = vinfo(&p)?;
        let mut r =
            Row::new("decode", "Decode throughput", name, "faster than today at <= 1/2 the CPU; precision kept");
        let null = |pre: &[&str]| {
            let mut a = av(pre);
            a.extend(av(&["-i", &s(&p), "-an", "-f", "null", "-"]));
            a
        };
        let variants = [
            ("VideoToolbox, threads auto", null(&["-hwaccel", "videotoolbox", "-threads", "0"])),
            (
                "VideoToolbox, frames stay on the GPU",
                null(&["-hwaccel", "videotoolbox", "-hwaccel_output_format", "videotoolbox_vld"]),
            ),
            ("software, threads auto", null(&["-threads", "0"])),
        ];
        let today = av(&[
            "-hwaccel",
            "auto",
            "-i",
            &s(&p),
            "-an",
            "-vf",
            &today_scale(&v),
            "-f",
            "rawvideo",
            "-pix_fmt",
            "rgba",
            "-",
        ]);
        let (bm, label) = best_of(&variants, ctx.n(3, 2))?;
        r.best = Cell::Meas(fps_note(bm, v.frames, &label));
        r.today = Cell::Meas(fps_note(ff_median(&today, ctx.n(3, 2))?, v.frames, "hwaccel auto, RGBA through a pipe"));
        r.set_lightair(lightair::decode_meas(&p).map(|m| fps_note(m, v.frames, "")));
        r.judge(|l, _, t| l.rate().unwrap_or(0.0) >= t.rate().unwrap_or(0.0) && l.cpu_ms <= t.cpu_ms / 2.0);
        rows.push(r);
    }
    Ok(())
}

pub fn playback(ctx: &Ctx, rows: &mut Vec<Row>) -> Result<()> {
    for name in ["h264_1080p30_bf.mp4", "h264_4k60_bf.mp4", "hevc_4k60_10bit.mp4", "prores_422hq_4k60.mov"]
        .into_iter()
        .take(ctx.n(4, 2))
    {
        let Some(p) = file(name) else { continue };
        let v = vinfo(&p)?;
        let secs = v.dur.min(ctx.n(3, 2) as f64);
        let expected = (secs * v.fps).round() as u64;
        let mut r = Row::new("playback", "Playback CPU at real time", name, "real time, no drops, <= 1/2 today's CPU");
        let t = format!("{secs}");
        let best = av(&["-re", "-hwaccel", "videotoolbox", "-t", &t, "-i", &s(&p), "-an", "-f", "null", "-"]);
        let today = av(&[
            "-re",
            "-hwaccel",
            "auto",
            "-t",
            &t,
            "-i",
            &s(&p),
            "-an",
            "-vf",
            &today_scale(&v),
            "-f",
            "rawvideo",
            "-pix_fmt",
            "rgba",
            "-",
        ]);
        let mut b = run_ff(best, Options::default())?.0;
        b.note = format!("{secs} s of video, {:.0}% of one core", b.cpu_pct());
        let (mut td, done) = run_ff(today, Options::default())?;
        let got = done.stdout_bytes / (v.w as u64 * v.h as u64 * 4).max(1);
        td.note = format!("{got}/{expected} frames delivered, {:.0}% of one core", td.cpu_pct());
        r.best = Cell::Meas(b);
        r.today = Cell::Meas(td);
        r.set_lightair(lightair::playback_meas(&p, secs));
        r.judge(|l, _, t| l.cpu_ms <= t.cpu_ms / 2.0 && l.wall_ms <= secs * 1050.0);
        rows.push(r);
    }
    Ok(())
}

struct Lcg(u64);
impl Lcg {
    fn next(&mut self, n: usize) -> usize {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        ((self.0 >> 33) as usize) % n.max(1)
    }
}

const SCRUB: (u32, u32) = (480, 270);

/// Two frames are the same when their times agree to this (the first frame of an edit that
/// starts inside a frame is shown from time 0 though it began a little earlier).
const AVF_TOLERANCE_MS: f64 = 2.0;

pub fn scrub(ctx: &Ctx, rows: &mut Vec<Row>) -> Result<()> {
    for name in [
        "h264_1080p30_bf.mp4",
        "hevc_4k60_10bit.mp4",
        "vfr_phone_rot90.mp4",
        "editlist_trim.mp4",
        "prores_422hq_1080p30.mov",
    ]
    .into_iter()
    .take(ctx.n(5, 2))
    {
        let Some(p) = file(name) else { continue };
        let times = frame_times(&p)?;
        if times.len() < 4 {
            continue;
        }
        let mut rng = Lcg(0x5eed_1234);
        let picks: Vec<usize> = (0..ctx.n(12, 5)).map(|_| rng.next(times.len())).collect();
        let (mut today_runs, mut best_vt, mut best_sw, mut exact, mut worst) =
            (Vec::new(), Vec::new(), Vec::new(), 0usize, 99.0f64);
        let mut want_idx = Vec::new();
        let mut at_ms = Vec::new();
        for &n in &picks {
            // the first whole millisecond inside the frame's interval
            let t_ms = (times[n] * 1000.0 - 1e-6).ceil().max(0.0) as u64;
            let expected = times.partition_point(|&t| t * 1000.0 <= t_ms as f64 + 1e-6).saturating_sub(1);
            want_idx.push(expected);
            at_ms.push(t_ms);
            let ss = format!("{:.3}", t_ms as f64 / 1000.0);
            // today's `frame_at`
            let today = av(&[
                "-ss",
                &ss,
                "-i",
                &s(&p),
                "-frames:v",
                "1",
                "-vf",
                &format!("scale={}:{}", SCRUB.0, SCRUB.1),
                "-f",
                "rawvideo",
                "-pix_fmt",
                "rgba",
                "-",
            ]);
            let (m, done) = run_ff(today, Options { keep_stdout: true, feed: None })?;
            today_runs.push(m);
            // the frame that should be shown
            let reference = av(&[
                "-i",
                &s(&p),
                "-vf",
                &format!("select=eq(n\\,{expected}),scale={}:{}", SCRUB.0, SCRUB.1),
                "-fps_mode",
                "passthrough",
                "-frames:v",
                "1",
                "-f",
                "rawvideo",
                "-pix_fmt",
                "rgba",
                "-",
            ]);
            let (_, rf) = run_ff(reference, Options { keep_stdout: true, feed: None })?;
            let q = metrics::psnr(&done.stdout, &rf.stdout);
            worst = worst.min(q);
            if q >= 45.0 {
                exact += 1;
            }
            let best = |pre: &[&str]| {
                let mut a = av(pre);
                a.extend(av(&["-ss", &ss, "-i", &s(&p), "-frames:v", "1", "-f", "null", "-"]));
                a
            };
            best_vt.push(run_ff(best(&["-hwaccel", "videotoolbox", "-threads", "0"]), Options::default())?.0);
            best_sw.push(run_ff(best(&["-threads", "0"]), Options::default())?.0);
        }
        let summarise = |runs: &[Meas], extra: String| {
            let mut walls: Vec<f64> = runs.iter().map(|m| m.wall_ms).collect();
            let p95 = proc::percentile(&mut walls, 0.95);
            let mut m = median_of(runs.to_vec());
            m.note = format!("median per seek, p95 {p95:.0} ms{extra}");
            m
        };
        let mut r = Row::new(
            "scrub",
            "Scrub: seek to the frame shown at a time in whole ms",
            name,
            "in cache < 1 frame time, else <= 1/2 of today; every frame exact",
        );
        r.today = Cell::Meas(summarise(
            &today_runs,
            format!("; exact frame {exact}/{} (worst PSNR {worst:.1} dB)", picks.len()),
        ));
        let (mv, ms) = (median_of(best_vt.clone()).wall_ms, median_of(best_sw.clone()).wall_ms);
        let (runs, label) = if mv < ms { (best_vt, "VideoToolbox") } else { (best_sw, "software, threads auto") };
        r.best = Cell::Meas(summarise(&runs, format!("; {label}; exactness not checked")));
        match lightair::scrub(&p, &at_ms, &times, SCRUB) {
            Ok(res) => {
                let cold: Vec<Meas> = res
                    .iter()
                    .map(|s| Meas { wall_ms: s.ready_ms, cpu_ms: s.cpu_ms, rss_mb: s.rss_mb, ..Default::default() })
                    .collect();
                let cached: Vec<f64> = res.iter().map(|s| s.cached_ms).collect();
                let rgba: Vec<f64> = res.iter().map(|s| s.rgba_ms).collect();
                let by_index = res.iter().zip(&want_idx).filter(|(s, w)| s.index == **w as u64).count();
                // the decoded luma plane against FFmpeg's exact frame of that number, unscaled
                // and unconverted (the decoders are bit-exact: a match is 99 dB)
                // PSNR of each seek's luma against FFmpeg's frame number `n + shift`
                let luma_vs = |shift: i64| -> Result<f64> {
                    let mut worst = 99.0f64;
                    for (s, &n) in res.iter().zip(&want_idx) {
                        let pix = if s.luma_wide { "yuv420p10le" } else { "yuv420p" };
                        let reference = av(&[
                            "-noautorotate",
                            "-i",
                            &self::s(&p),
                            "-vf",
                            &format!("select=eq(n\\,{})", (n as i64 + shift).max(0)),
                            "-fps_mode",
                            "passthrough",
                            "-frames:v",
                            "1",
                            "-f",
                            "rawvideo",
                            "-pix_fmt",
                            pix,
                            "-",
                        ]);
                        let (_, rf) = run_ff(reference, Options { keep_stdout: true, feed: None })?;
                        let y = &rf.stdout[..s.luma.len().min(rf.stdout.len())];
                        worst = worst.min(if y.len() != s.luma.len() {
                            0.0
                        } else if s.luma_wide {
                            metrics::psnr16(&s.luma, y, 1023.0).0.min(99.0)
                        } else {
                            metrics::psnr(&s.luma, y)
                        });
                    }
                    Ok(worst)
                };
                // the decoders are bit-exact (99 dB); ProRes is not identical to FFmpeg's software
                // decode (it is not bit-exact by its specification: about 74 dB), a wrong frame is under 30
                let worst_y = luma_vs(0)?;
                let mut off_by = String::new();
                if worst_y < 40.0 && luma_vs(-1)? >= 40.0 {
                    off_by = "; every frame is the one FFmpeg numbers one earlier: this file's edit list starts inside a frame, which Lightair shows from the start of the edit and FFmpeg skips".into();
                }
                // the second oracle: the frame the operating system shows at each time
                let avf = crate::avf::frame_times_ms(&p, &at_ms);
                let avf_note;
                let mut matches_os = None;
                match &avf {
                    Some(t) => {
                        let ok = res
                            .iter()
                            .zip(t)
                            .filter(|(s, a)| a.is_some_and(|a| (s.time_ms - a).abs() <= AVF_TOLERANCE_MS))
                            .count();
                        let worst_dt = res
                            .iter()
                            .zip(t)
                            .filter_map(|(s, a)| a.map(|a| (s.time_ms - a).abs()))
                            .fold(0.0f64, f64::max);
                        matches_os = Some(ok);
                        avf_note = format!(
                            "; AVFoundation shows the same frame at {ok}/{} times (worst time difference {worst_dt:.2} ms)",
                            picks.len()
                        );
                    }
                    None => avf_note = "; AVFoundation oracle not available".to_string(),
                }
                if worst_y < 40.0 && matches_os == Some(picks.len()) {
                    off_by.push_str("; matches the OS (AVFoundation); FFmpeg differs by its edit-list handling");
                }
                let exact = match matches_os {
                    Some(n) => n,
                    None if worst_y >= 40.0 => by_index,
                    None => 0,
                };
                let (med_cached, med_rgba) =
                    (proc::percentile(&mut cached.clone(), 0.5), proc::percentile(&mut rgba.clone(), 0.5));
                let frame_ms = (times[times.len() - 1] - times[0]) * 1000.0 / (times.len() - 1) as f64;
                r.lightair = Cell::Meas(summarise(
                    &cold,
                    format!(
                        "; picture ready (a GPU picture counts), cold; exact frame {exact}/{} (against AVFoundation, the OS; FFmpeg's frame number {by_index}/{}, luma plane against FFmpeg's frame worst {worst_y:.0} dB{off_by}{avf_note}); the same seek again {med_cached:.3} ms (a frame is {frame_ms:.1} ms); as RGBA at {}x{} through the Editor's frame_at: median {med_rgba:.0} ms",
                        picks.len(),
                        picks.len(),
                        SCRUB.0,
                        SCRUB.1
                    ),
                ));
                let all = exact == picks.len();
                r.judge(move |l, _, t| all && l.wall_ms <= t.wall_ms / 2.0);
            }
            Err(e) => r.lightair = Cell::Text(format!("pending: {e}")),
        }
        rows.push(r);
    }
    Ok(())
}

pub fn filmstrip(ctx: &Ctx, rows: &mut Vec<Row>) -> Result<()> {
    for name in ["h264_1080p30_bf.mp4", "hevc_4k60_8bit.mp4", "h264_4k60_bf.mp4"].into_iter().take(ctx.n(3, 1)) {
        let Some(p) = file(name) else { continue };
        let mut r = Row::new("filmstrip", "Filmstrip (keyframes, 160x90)", name, ">= 2x faster than today");
        let vf = "fps=2:eof_action=pass,scale=160:90";
        let best = av(&["-skip_frame", "nokey", "-threads", "0", "-i", &s(&p), "-an", "-vf", vf, "-f", "null", "-"]);
        let today =
            av(&["-skip_frame", "nokey", "-i", &s(&p), "-an", "-vf", vf, "-f", "rawvideo", "-pix_fmt", "bgra", "-"]);
        r.best = Cell::Meas(ff_median(&best, ctx.n(5, 3))?);
        r.today = Cell::Meas(ff_median(&today, ctx.n(5, 3))?);
        r.set_lightair(lightair::filmstrip_meas(&p));
        r.judge(|l, _, t| l.wall_ms * 2.0 <= t.wall_ms);
        rows.push(r);
    }
    Ok(())
}

/// VMAF (the `vmaf` tool), when it's there, between two raw yuv420p files of the same size.
pub fn vmaf(reference: &Path, distorted: &Path, w: u32, h: u32) -> Option<f64> {
    let out = work_dir().join("vmaf.json");
    let mut c = Command::new("vmaf");
    c.args([
        "--reference",
        &s(reference),
        "--distorted",
        &s(distorted),
        "--width",
        &w.to_string(),
        "--height",
        &h.to_string(),
    ])
    .args([
        "--pixel_format",
        "420",
        "--bitdepth",
        "8",
        "--model",
        "version=vmaf_v0.6.1",
        "--threads",
        "4",
        "--json",
        "--output",
        &s(&out),
    ]);
    c.stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
    if !c.status().ok()?.success() {
        return None;
    }
    let v: Value = serde_json::from_slice(&std::fs::read(&out).ok()?).ok()?;
    v["pooled_metrics"]["vmaf"]["mean"].as_f64()
}

/// Decodes `frames` frames of `path` as 8-bit yuv420p at `size` (or its own) into a raw file.
fn raw_yuv(path: &Path, size: Option<(u32, u32)>, frames: u32, out: &Path) -> Result<()> {
    let vf = size.map(|(w, h)| format!("scale={w}:{h}:flags=bicubic")).unwrap_or_else(|| "null".into());
    let (_, d) = run_ff(
        av(&[
            "-i",
            &s(path),
            "-vf",
            &vf,
            "-frames:v",
            &frames.to_string(),
            "-pix_fmt",
            "yuv420p",
            "-f",
            "rawvideo",
            "-",
        ]),
        Options { keep_stdout: true, feed: None },
    )?;
    std::fs::write(out, d.stdout)?;
    Ok(())
}

fn quality_note(reference: &Path, distorted: &Path, w: u32, h: u32) -> String {
    let v = vmaf(reference, distorted, w, h);
    let (a, b) = (std::fs::read(reference).unwrap_or_default(), std::fs::read(distorted).unwrap_or_default());
    let psnr = metrics::psnr(&a, &b);
    match v {
        Some(v) => format!("VMAF {v:.2}, PSNR {psnr:.1} dB"),
        None => format!("VMAF unavailable, PSNR {psnr:.1} dB"),
    }
}

pub fn proxy(ctx: &Ctx, rows: &mut Vec<Row>) -> Result<()> {
    let wd = work_dir();
    for name in ["h264_1080p30_bf.mp4", "h264_4k60_bf.mp4"].into_iter().take(ctx.n(2, 1)) {
        let Some(p) = file(name) else { continue };
        let v = vinfo(&p)?;
        let mut r = Row::new(
            "proxy",
            "Proxy (1080p H.264, keyframe every 15)",
            name,
            ">= 2x faster than today; tagged, real 10-bit if the source is",
        );
        let enc = ["-c:v", "h264_videotoolbox", "-b:v", "4000k", "-pix_fmt", "yuv420p", "-g", "15"];
        let scale = "scale=w=1920:h=1080:force_original_aspect_ratio=decrease:force_divisible_by=2";
        let (out_t, out_b) = (wd.join("proxy_today.mp4"), wd.join("proxy_best.mp4"));
        let mut today = av(&["-y", "-hwaccel", "auto", "-i", &s(&p), "-an", "-vf", scale]);
        today.extend(av(&enc));
        today.extend(av(&["-progress", "pipe:1", "-nostats", &s(&out_t)]));
        let mut best = av(&["-y", "-hwaccel", "videotoolbox", "-threads", "0", "-i", &s(&p), "-an", "-vf", scale]);
        best.extend(av(&enc));
        best.push(s(&out_b));
        let mut mt = run_ff(today, Options::default())?.0;
        let mut mb = run_ff(best, Options::default())?.0;
        mt.work = Some(v.frames as f64);
        mb.work = Some(v.frames as f64);
        // quality against the source scaled to the proxy's size
        let (pw, ph) =
            if v.w >= 1920 { (1920, (1920.0 * v.h as f64 / v.w as f64).round() as u32 & !1) } else { (v.w, v.h) };
        let n = 30.min(v.frames) as u32;
        let (rf, df) = (wd.join("proxy_ref.yuv"), wd.join("proxy_dis.yuv"));
        raw_yuv(&p, Some((pw, ph)), n, &rf)?;
        raw_yuv(&out_t, Some((pw, ph)), n, &df)?;
        mt.note = format!("{:.1} MB, {}", size_mb(&out_t), quality_note(&rf, &df, pw, ph));
        mb.note = format!("{:.1} MB", size_mb(&out_b));
        r.today = Cell::Meas(mt);
        r.best = Cell::Meas(mb);
        r.set_lightair(lightair::proxy_meas(&p, &wd.join("proxy_lightair.mp4")));
        r.judge(|l, _, t| l.wall_ms * 2.0 <= t.wall_ms);
        rows.push(r);
        for f in [out_t, out_b, rf, df] {
            let _ = std::fs::remove_file(f);
        }
    }
    Ok(())
}

fn feeder(frames: Arc<Vec<u8>>, per: usize, total: usize) -> Options {
    Options {
        keep_stdout: false,
        feed: Some(Box::new(move |w: &mut dyn Write| {
            for i in 0..total {
                let n = i % (frames.len() / per);
                if w.write_all(&frames[n * per..(n + 1) * per]).is_err() {
                    break;
                }
            }
        })),
    }
}

pub fn export(ctx: &Ctx, rows: &mut Vec<Row>) -> Result<()> {
    let wd = work_dir();
    let (w, h, nframes) = (1920usize, 1080usize, 30u32);
    let total = ctx.n(90, 45);
    let size = format!("{w}x{h}");
    let rgba = Arc::new(gen_frames("rgba", &size, nframes)?);
    let ref_yuv = wd.join("export_ref.yuv");
    std::fs::write(&ref_yuv, gen_frames("yuv420p", &size, nframes)?)?;
    // (id, input format of the best path, its frame bytes, encoder arguments, container)
    let presets: [(&str, &str, usize, Vec<String>, &str); 3] = [
        (
            "H.264",
            "nv12",
            w * h * 3 / 2,
            av(&["-c:v", "h264_videotoolbox", "-pix_fmt", "yuv420p", "-profile:v", "high", "-q:v", "76", "-g", "60"]),
            "mp4",
        ),
        (
            "HEVC Main10",
            "p010le",
            w * h * 3,
            av(&["-c:v", "hevc_videotoolbox", "-pix_fmt", "p010le", "-tag:v", "hvc1", "-q:v", "76", "-g", "60"]),
            "mp4",
        ),
        (
            "ProRes 422 HQ",
            "p210le",
            w * h * 4,
            av(&["-c:v", "prores_videotoolbox", "-profile:v", "3", "-pix_fmt", "p210le"]),
            "mov",
        ),
    ];
    for (label, in_pix, in_bytes, vargs, ext) in presets {
        let mut r = Row::new(
            "export",
            &format!("Export {label} (1080p30, {total} frames)"),
            "generated test sequence",
            ">= 1.5x today's speed; VMAF at the same size >= today; real 10-bit; colour tags",
        );
        let run = |input_pix: &str, per: usize, frames: Arc<Vec<u8>>, tag: &str| -> Result<(Meas, PathBuf)> {
            let out = wd.join(format!("export_{tag}.{ext}"));
            let mut a = av(&["-y", "-f", "rawvideo", "-pix_fmt", input_pix, "-s", &size, "-r", "30", "-i", "-"]);
            a.extend(vargs.clone());
            a.extend(av(&["-an", "-movflags", "+faststart", &s(&out)]));
            let (m, _) = run_ff(a, feeder(frames, per, total))?;
            Ok((m, out))
        };
        let (mut mt, out_t) = run("rgba", w * h * 4, rgba.clone(), "today")?;
        let best_frames = Arc::new(gen_frames(in_pix, &size, nframes)?);
        debug_assert_eq!(best_frames.len(), in_bytes * nframes as usize);
        let (mut mb, out_b) = run(in_pix, in_bytes, best_frames, "best")?;
        for (m, out) in [(&mut mt, &out_t), (&mut mb, &out_b)] {
            m.work = Some(total as f64);
            let dis = wd.join("export_dis.yuv");
            raw_yuv(out, None, nframes, &dis)?;
            m.note = format!(
                "fps; {:.1} MB, {}; frame producer not counted",
                size_mb(out),
                quality_note(&ref_yuv, &dis, w as u32, h as u32)
            );
            let _ = std::fs::remove_file(&dis);
        }
        r.today = Cell::Meas(mt);
        r.best = Cell::Meas(mb);
        r.set_lightair(lightair::export_meas(label, &wd.join(format!("export_lightair.{ext}"))));
        r.judge(|l, _, t| l.wall_ms * 1.5 <= t.wall_ms);
        rows.push(r);
        for f in [out_t, out_b] {
            let _ = std::fs::remove_file(f);
        }
    }
    // GIF: today's palette graph. Judged twice, both GIFs the same way: scaled (960 wide), each
    // first frame against the source frame scaled by Lanczos-3 in linear light (the downscale the
    // plan requires; FFmpeg's gamma-space Lanczos, its own scaler, printed beside it); and at the
    // source's size, where only the palette and dither count, against the source frame.
    let mut r = Row::new(
        "export",
        &format!("Export GIF (1080p to 960 wide, {} frames)", total / 3),
        "generated test sequence",
        ">= today; SSIM at least as good scaled (linear-light reference) and at the source's size",
    );
    let out = wd.join("export_today.gif");
    let graph = "[0:v]fps=15,scale='min(960,iw)':-2:flags=lanczos,split[a][b];[a]palettegen=stats_mode=diff[p];[b][p]paletteuse=dither=bayer:bayer_scale=4";
    let gif_args = |graph: &str, out: &Path| {
        av(&[
            "-y",
            "-f",
            "rawvideo",
            "-pix_fmt",
            "rgba",
            "-s",
            &size,
            "-r",
            "30",
            "-i",
            "-",
            "-filter_complex",
            graph,
            "-loop",
            "0",
            &s(out),
        ])
    };
    let (mut m, _) = run_ff(gif_args(graph, &out), feeder(rgba.clone(), w * h * 4, total))?;
    let first_frame = |gif: &Path| -> Result<Vec<u8>> {
        let (_, d) = run_ff(
            av(&["-i", &s(gif), "-frames:v", "1", "-f", "rawvideo", "-pix_fmt", "rgba", "-"]),
            Options { keep_stdout: true, feed: None },
        )?;
        Ok(d.stdout)
    };
    let gif0 = first_frame(&out)?;
    let first = &rgba[..w * h * 4];
    let refs = gif_references(first, (w, h), (960, 540))?;
    // palette and dither alone: today's graph at the source's size
    let full = wd.join("export_today_fullsize.gif");
    run_ff(
        gif_args(
            "[0:v]fps=15,split[a][b];[a]palettegen=stats_mode=diff[p];[b][p]paletteuse=dither=bayer:bayer_scale=4",
            &full,
        ),
        feeder(rgba.clone(), w * h * 4, nframes as usize),
    )?;
    let full0 = first_frame(&full)?;
    m.note = format!("{:.2} MB; {}", size_mb(&out), gif_quality(&gif0, &refs, &full0, first, (w, h), size_mb(&full)));
    let _ = std::fs::remove_file(&full);
    r.today = Cell::Meas(m.clone());
    r.best = Cell::Text("same command (GIF has no hardware or threaded path)".into());
    r.set_lightair(lightair::gif_meas(&wd.join("export_lightair.gif")));
    r.judge(|l, _, _| l.wall_ms <= m.wall_ms);
    if r.best.meas().is_none()
        && let Some(l) = r.lightair.meas()
    {
        // speed, and SSIM at least as good both ways (compared as printed, 3 decimals)
        let at_least = |key: &str| {
            let v =
                |note: &str| note.split(key).nth(1).and_then(|t| t.split([',', ' ', ')']).next()?.parse::<f64>().ok());
            matches!((v(&l.note), v(&m.note)), (Some(a), Some(b)) if a + 1e-9 >= b)
        };
        let quality_ok = at_least("linear-ref SSIM ") && at_least("source-size SSIM ");
        r.verdict = if l.wall_ms <= m.wall_ms && quality_ok { Verdict::Pass } else { Verdict::Fail };
    }
    rows.push(r);
    let _ = std::fs::remove_file(out);
    let _ = std::fs::remove_file(ref_yuv);
    Ok(())
}

/// The two references a scaled GIF's first frame is scored against: the source frame scaled by
/// Lanczos-3 in linear light, and by FFmpeg's Lanczos in gamma-encoded RGB.
pub struct GifRefs {
    pub linear: Vec<u8>,
    pub gamma: Vec<u8>,
    pub size: (usize, usize),
}

pub fn gif_references(first: &[u8], from: (usize, usize), to: (usize, usize)) -> Result<GifRefs> {
    let frame = Arc::new(first.to_vec());
    let (_, gamma) = run_ff(
        av(&[
            "-f",
            "rawvideo",
            "-pix_fmt",
            "rgba",
            "-s",
            &format!("{}x{}", from.0, from.1),
            "-i",
            "-",
            "-frames:v",
            "1",
            "-vf",
            &format!("scale={}:{}:flags=lanczos", to.0, to.1),
            "-f",
            "rawvideo",
            "-pix_fmt",
            "rgba",
            "-",
        ]),
        Options {
            keep_stdout: true,
            feed: Some(Box::new(move |w: &mut dyn Write| {
                let _ = w.write_all(&frame);
            })),
        },
    )?;
    Ok(GifRefs { linear: scale_linear(first, from, to), gamma: gamma.stdout, size: to })
}

/// A GIF's quality note, the same for both sides: its scaled first frame against both
/// references, and the first frame of a GIF made at the source's size against the source frame.
pub fn gif_quality(
    scaled: &[u8],
    refs: &GifRefs,
    full: &[u8],
    source: &[u8],
    source_size: (usize, usize),
    full_mb: f64,
) -> String {
    let (sw, sh) = refs.size;
    format!(
        "first frame scaled: linear-ref SSIM {:.3}, PSNR {:.1} dB (gamma-ref SSIM {:.3}, PSNR {:.1} dB); at the \
         source's size (palette and dither alone): source-size SSIM {:.3}, PSNR {:.1} dB ({:.2} MB)",
        metrics::ssim_rgba(scaled, &refs.linear, sw, sh),
        metrics::psnr(scaled, &refs.linear),
        metrics::ssim_rgba(scaled, &refs.gamma, sw, sh),
        metrics::psnr(scaled, &refs.gamma),
        metrics::ssim_rgba(full, source, source_size.0, source_size.1),
        metrics::psnr(full, source),
        full_mb,
    )
}

/// RGBA pictures (frames one after another) scaled to `to` by Lanczos-3 in linear light (sRGB
/// decoded, filtered, encoded again), with no ringing control: the reference a scaled export is
/// judged against.
pub fn scale_linear(rgba: &[u8], from: (usize, usize), to: (usize, usize)) -> Vec<u8> {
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
    let (tx, ty) = (taps(w0, w1), taps(h0, h1));
    let mut out = Vec::with_capacity(rgba.len() / (w0 * h0) * w1 * h1 * 4);
    for frame in rgba.chunks_exact(w0 * h0 * 4) {
        let src: Vec<f32> = frame.iter().map(|v| table[*v as usize]).collect();
        let mut mid = vec![0f32; w1 * h0 * 4];
        for y in 0..h0 {
            for (x, t) in tx.iter().enumerate() {
                for c in 0..4 {
                    mid[(y * w1 + x) * 4 + c] = t.iter().map(|(i, w)| src[(y * w0 + i) * 4 + c] * w).sum();
                }
            }
        }
        for t in &ty {
            for x in 0..w1 {
                for c in 0..4 {
                    let v: f32 = t.iter().map(|(i, w)| mid[(i * w1 + x) * 4 + c] * w).sum();
                    out.push(if c == 3 { (v.clamp(0.0, 1.0) * 255.0).round() as u8 } else { enc(v) });
                }
            }
        }
    }
    out
}

/// The colour rows: file, label, how the file's values reach an sRGB display (`colour_ref`).
fn bars_files() -> Vec<(&'static str, &'static str, Spec)> {
    let sdr = |kr_kb, full_range, bt2020| Spec { kr_kb, full_range, depth: 8, signal: Signal::Sdr, bt2020 };
    let (k601, k709, k2020) = ((0.299, 0.114), (0.2126, 0.0722), (0.2627, 0.0593));
    let hdr = |signal| Spec { kr_kb: k2020, full_range: false, depth: 10, signal, bt2020: true };
    vec![
        ("bars_bt601_limited.mp4", "BT.601 limited", sdr(k601, false, false)),
        ("bars_bt601_full.mp4", "BT.601 full", sdr(k601, true, false)),
        ("bars_bt709_limited.mp4", "BT.709 limited", sdr(k709, false, false)),
        ("bars_bt709_full.mp4", "BT.709 full", sdr(k709, true, false)),
        ("bars_bt2020_limited.mp4", "BT.2020 limited", sdr(k2020, false, true)),
        ("bars_bt2020_full.mp4", "BT.2020 full", sdr(k2020, true, true)),
        ("bars_bt709_limited_untagged_720p.mp4", "BT.709 limited, no tags (720p)", sdr(k709, false, false)),
        ("bars_pq_hevc10.mp4", "PQ, BT.2020, tone mapped", hdr(Signal::Pq)),
        ("bars_hlg_hevc10.mp4", "HLG, BT.2020, tone mapped", hdr(Signal::Hlg)),
    ]
}

/// The Y', Cb, Cr codes at each bar's centre in the file's first frame (FFmpeg's software
/// decode, 4:2:0, raw), at the file's bit depth.
fn bar_codes(p: &Path, w: usize, h: usize, depth: u32) -> Result<Vec<[u16; 3]>> {
    let pix = if depth > 8 { "yuv420p10le" } else { "yuv420p" };
    let (_, d) = run_ff(
        av(&["-hwaccel", "none", "-i", &s(p), "-frames:v", "1", "-pix_fmt", pix, "-f", "rawvideo", "-"]),
        Options { keep_stdout: true, feed: None },
    )?;
    let b = if depth > 8 { 2 } else { 1 };
    let at = |plane_off: usize, stride: usize, x: usize, y: usize| -> u16 {
        let o = plane_off + (y * stride + x) * b;
        if b == 2 { u16::from_le_bytes([d.stdout[o], d.stdout[o + 1]]) } else { d.stdout[o] as u16 }
    };
    let (cw, ch) = (w / 2, h / 2);
    Ok((0..8)
        .map(|i| {
            let (cx, cy) = ((i * 2 + 1) * w / 16, h / 2);
            [at(0, w, cx, cy), at(w * h * b, cw, cx / 2, cy / 2), at((w * h + cw * ch) * b, cw, cx / 2, cy / 2)]
        })
        .collect())
}

/// dE2000 of each bar's centre in an RGBA picture against the expected colours: (mean, max).
fn bars_de(rgba: &[u8], w: usize, h: usize, want: &[[u8; 3]]) -> (f64, f64) {
    let (mut sum, mut max) = (0.0, 0.0f64);
    for (i, want) in want.iter().enumerate() {
        let (cx, cy) = ((i * 2 + 1) * w / 16, h / 2);
        let mut acc = [0f64; 3];
        for dy in 0..9 {
            for dx in 0..9 {
                let o = ((cy + dy - 4) * w + cx + dx - 4) * 4;
                for c in 0..3 {
                    acc[c] += rgba[o + c] as f64;
                }
            }
        }
        let got = [(acc[0] / 81.0).round() as u8, (acc[1] / 81.0).round() as u8, (acc[2] / 81.0).round() as u8];
        let de = metrics::ciede2000(metrics::srgb_to_lab(*want), metrics::srgb_to_lab(got));
        sum += de;
        max = max.max(de);
    }
    (sum / want.len() as f64, max)
}

pub fn colour(ctx: &Ctx, rows: &mut Vec<Row>) -> Result<()> {
    let files = bars_files();
    for (name, label, spec) in files.iter().take(ctx.n(files.len(), 3)) {
        let Some(p) = file(name) else { continue };
        let v = vinfo(&p)?;
        let (w, h) = (v.w as usize, v.h as usize);
        let hdr = !matches!(spec.signal, Signal::Sdr);
        // pass below this: 1 for SDR; HDR's 10-bit steep curves get a little more
        let limit = if hdr { 2.0 } else { 1.0 };
        // the coded samples at each bar's centre, from a bit-exact decode of the file itself
        let codes = bar_codes(&p, w, h, spec.depth)?;
        let want: Vec<[u8; 3]> = codes.iter().map(|c| colour_ref::display(spec, *c, false)).collect();
        let want_g24: Vec<[u8; 3]> = codes.iter().map(|c| colour_ref::display(spec, *c, true)).collect();
        let mut r = Row::new(
            "colour",
            &format!("Colour: bars through the decode path ({label})"),
            name,
            &format!(
                "dE2000 < {limit} against the display colours worked out from {}",
                if hdr {
                    "BT.2100, BT.2408 and BT.2087"
                } else if spec.bt2020 {
                    "BT.2020 and BT.2087"
                } else {
                    "the source colours"
                }
            ),
        );
        let today = av(&[
            "-i",
            &s(&p),
            "-frames:v",
            "1",
            "-vf",
            &format!("scale={}:{}", v.w, v.h),
            "-f",
            "rawvideo",
            "-pix_fmt",
            "rgba",
            "-",
        ]);
        let best = av(&[
            "-i",
            &s(&p),
            "-frames:v",
            "1",
            "-vf",
            &format!("scale={}:{}:flags=accurate_rnd+full_chroma_int", v.w, v.h),
            "-f",
            "rawvideo",
            "-pix_fmt",
            "rgba",
            "-",
        ]);
        let text = |args: Vec<String>| -> Result<Cell> {
            let (_, d) = run_ff(args, Options { keep_stdout: true, feed: None })?;
            let (mean, max) = bars_de(&d.stdout, w, h, &want);
            Ok(Cell::Text(format!("dE2000 mean {mean:.2}, max {max:.2}")))
        };
        r.today = text(today)?;
        r.best = text(best)?;
        match lightair::first_frame_rgba(&p) {
            Ok((fw, fh, px)) => {
                let (mean, max) = bars_de(&px, fw as usize, fh as usize, &want);
                let mut t = format!("dE2000 mean {mean:.2}, max {max:.2}");
                if spec.bt2020 && !hdr {
                    let (m2, x2) = bars_de(&px, fw as usize, fh as usize, &want_g24);
                    t.push_str(&format!(
                        " (against a pure 2.4 power decoding, BT.1886's display: mean {m2:.2}, max {x2:.2})"
                    ));
                }
                r.lightair = Cell::Text(t);
                r.verdict = if max < limit { Verdict::Pass } else { Verdict::Fail };
            }
            Err(e) => r.lightair = Cell::Text(format!("pending: {e}")),
        }
        rows.push(r);
    }
    Ok(())
}

/// ProRes is not bit-exact by its specification (the inverse transform has a tolerance), so its
/// decoders are compared by PSNR per plane, over this many frames; it passes at or above this.
const PRORES_FRAMES: usize = 30;
const PRORES_MIN_DB: f64 = 70.0;

/// "Y 74.2 dB (max 1), Cb ..." for 10-bit 4:2:2 planar bytes against a reference, and whether
/// every plane reaches `PRORES_MIN_DB`.
fn plane_psnr_text(got: &[u8], reference: &[u8], w: usize, h: usize) -> (String, bool) {
    let frame = w * h * 2 * 2;
    let n = (got.len().min(reference.len())) / frame;
    if n == 0 {
        return ("no whole frame to compare".into(), false);
    }
    let (ys, cs) = (w * h * 2, (w / 2) * h * 2);
    let mut text = Vec::new();
    let mut ok = got.len() == reference.len();
    for (i, name) in ["Y", "Cb", "Cr"].into_iter().enumerate() {
        // the plane over every frame, pooled
        let (mut a, mut b) = (Vec::new(), Vec::new());
        for f in 0..n {
            let (off, len) = match i {
                0 => (0, ys),
                1 => (ys, cs),
                _ => (ys + cs, cs),
            };
            let o = f * frame + off;
            a.extend_from_slice(&got[o..o + len]);
            b.extend_from_slice(&reference[o..o + len]);
        }
        let (db, max) = metrics::psnr16(&a, &b, 1023.0);
        ok &= db >= PRORES_MIN_DB;
        text.push(if db.is_infinite() {
            format!("{name} identical")
        } else {
            format!("{name} {db:.1} dB (max diff {max})")
        });
    }
    (format!("{} over {n} frames", text.join(", ")), ok)
}

pub fn correctness(ctx: &Ctx, rows: &mut Vec<Row>) -> Result<()> {
    // bit-exact decoders: the planes' hash is FFmpeg's software decode's
    for (name, pix) in [
        ("h264_1080p30_bf.mp4", "yuv420p"),
        ("hevc_4k60_8bit.mp4", "yuv420p"),
        ("hevc_4k60_10bit.mp4", "yuv420p10le"),
        ("av1_1080p30.mp4", "yuv420p"),
        ("vp9_720p25.webm", "yuv420p"),
    ]
    .into_iter()
    .take(ctx.n(5, 1))
    {
        let Some(p) = file(name) else { continue };
        let hash = |hw: &str| -> Result<String> {
            let (_, d) = run_ff(
                av(&[
                    "-hwaccel",
                    hw,
                    "-i",
                    &s(&p),
                    "-map",
                    "0:v:0",
                    "-pix_fmt",
                    pix,
                    "-f",
                    "hash",
                    "-hash",
                    "sha256",
                    "-",
                ]),
                Options { keep_stdout: true, feed: None },
            )?;
            Ok(String::from_utf8_lossy(&d.stdout).trim().trim_start_matches("SHA256=").chars().take(12).collect())
        };
        let sw = hash("none")?;
        // a hardware decode FFmpeg can't do for this codec is just left out
        let vt = hash("videotoolbox").ok();
        let mut r = Row::new("correct", "Decode correctness (YUV hash)", name, "identical to FFmpeg's software decode");
        r.best = Cell::Text(match &vt {
            Some(v) => format!("VideoToolbox {v}"),
            None => "no VideoToolbox decode for this file".into(),
        });
        r.today = Cell::Text(format!(
            "software {sw}{}",
            match &vt {
                Some(v) if *v == sw => " (VideoToolbox identical)",
                Some(_) => " (VideoToolbox DIFFERS)",
                None => "",
            }
        ));
        let soft = lightair::decode_hash_soft(&p);
        match lightair::decode_hash(&p) {
            Ok(h) => {
                let same = |a: &str, b: &str| a.starts_with(b) || b.starts_with(a);
                let ok = same(&sw, &h) && soft.as_deref().is_none_or(|sh| same(&sw, sh));
                r.lightair = Cell::Text(match &soft {
                    Some(sh) => format!(
                        "{h} (the reader's decoder); Lightair's software decoder {sh} ({})",
                        if same(&sw, sh) { "identical" } else { "DIFFERS" }
                    ),
                    None => format!("{h} (the reader's decoder; no software decoder for this codec)"),
                });
                r.verdict = if ok { Verdict::Pass } else { Verdict::Fail };
            }
            Err(e) => r.lightair = Cell::Text(format!("pending: {e}")),
        }
        rows.push(r);
    }
    // ProRes: by PSNR per plane against FFmpeg's software decode
    if ctx.n(1, 0) > 0
        && let Some(p) = file("prores_422hq_1080p30.mov")
    {
        let v = vinfo(&p)?;
        let (w, h) = (v.w as usize, v.h as usize);
        let n = PRORES_FRAMES.to_string();
        let raw = |hw: &str| -> Result<Vec<u8>> {
            let (_, d) = run_ff(
                av(&[
                    "-hwaccel",
                    hw,
                    "-i",
                    &s(&p),
                    "-map",
                    "0:v:0",
                    "-frames:v",
                    &n,
                    "-pix_fmt",
                    "yuv422p10le",
                    "-f",
                    "rawvideo",
                    "-",
                ]),
                Options { keep_stdout: true, feed: None },
            )?;
            Ok(d.stdout)
        };
        let reference = raw("none")?;
        let mut r = Row::new(
            "correct",
            "Decode correctness (ProRes: PSNR per plane against FFmpeg's software decode)",
            "prores_422hq_1080p30.mov",
            &format!("every plane >= {PRORES_MIN_DB:.0} dB (ProRes is not bit-exact by its specification)"),
        );
        let (vt_text, _) = plane_psnr_text(&raw("videotoolbox")?, &reference, w, h);
        r.best = Cell::Text(format!("FFmpeg's VideoToolbox: {vt_text}"));
        r.today = Cell::Text(format!("software decode is the reference ({PRORES_FRAMES} frames)"));
        let mut parts = Vec::new();
        let mut all = true;
        let mut any = false;
        for (label, soft) in [("the reader's decoder (VideoToolbox)", false), ("Lightair's software decoder", true)] {
            match lightair::decode_raw(&p, soft, PRORES_FRAMES) {
                Ok(got) => {
                    let (t, ok) = plane_psnr_text(&got, &reference, w, h);
                    parts.push(format!("{label}: {t}{}", if ok { "" } else { " BELOW THE THRESHOLD" }));
                    all &= ok;
                    any = true;
                }
                Err(e) => parts.push(format!("{label}: pending ({e})")),
            }
        }
        r.lightair = Cell::Text(parts.join("; "));
        r.verdict = if !any {
            Verdict::Pending
        } else if all {
            Verdict::Pass
        } else {
            Verdict::Fail
        };
        rows.push(r);
    }
    Ok(())
}
