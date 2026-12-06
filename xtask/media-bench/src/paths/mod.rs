//! The §3.3 paths: each section times Lightair's side and FFmpeg's two ways on the same files.
//! FFmpeg "best" is its best settings for the job (`-hwaccel videotoolbox` on macOS, `d3d11va`
//! on Windows, as `crate::platform` sets; `-threads 0`, no output conversion, minimal probe
//! flags); "today" is Lightair's current command lines (`lightair-render/src/media.rs`,
//! `sound.rs`, `exporter.rs`).

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result};
use serde_json::Value;

use crate::corpus;
use crate::proc::{self, Meas, Options, measure};
use crate::table::{Cell, Row};

mod audio;
mod probe;
pub(crate) mod video;

pub struct Ctx {
    pub quick: bool,
    pub only: Option<String>,
}

impl Ctx {
    pub fn wants(&self, id: &str) -> bool {
        self.only.as_deref().is_none_or(|o| id.contains(o) || o == "all")
    }
    /// `full` runs in a normal run, `quick` in `--quick`.
    pub fn n(&self, full: usize, quick: usize) -> usize {
        if self.quick { quick } else { full }
    }
}

pub fn run_all(ctx: &Ctx) -> Vec<Row> {
    let mut rows = Vec::new();
    type Section = fn(&Ctx, &mut Vec<Row>) -> Result<()>;
    let sections: [(&str, Section); 13] = [
        ("probe", probe::probe),
        ("demux", video::demux),
        ("decode", video::decode),
        ("playback", video::playback),
        ("scrub", video::scrub),
        ("filmstrip", video::filmstrip),
        ("waveform", audio::waveform),
        ("proxy", video::proxy),
        ("export", video::export),
        ("sound", audio::sound),
        ("avsync", audio::avsync),
        ("colour", video::colour),
        ("correct", video::correctness),
    ];
    for (id, f) in sections {
        if !ctx.wants(id) {
            continue;
        }
        eprintln!("== {id}");
        if let Err(e) = f(ctx, &mut rows) {
            eprintln!("   {id} failed: {e:#}");
            let mut r = Row::new("error", id, "-", "-");
            r.best = Cell::Text(format!("error: {e:#}"));
            rows.push(r);
        }
    }
    rows
}

pub fn work_dir() -> PathBuf {
    let d = corpus::dir().join("work");
    let _ = std::fs::create_dir_all(&d);
    d
}

pub fn av(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

pub fn file(name: &str) -> Option<PathBuf> {
    let p = corpus::path(name);
    if p.is_none() {
        eprintln!("   (corpus file {name} missing; run `cargo xtask media-bench corpus`)");
    }
    p
}

pub fn s(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}

/// Runs ffmpeg with the arguments, measured; fails if it exits with an error.
pub fn run_ff(args: Vec<String>, opts: Options) -> Result<(Meas, proc::Done)> {
    let done = measure(proc::ffmpeg_owned(&args), opts)?;
    anyhow::ensure!(done.success, "ffmpeg {} failed", args.join(" "));
    Ok((done.meas.clone(), done))
}

pub fn median_of(mut runs: Vec<Meas>) -> Meas {
    proc::median(std::mem::take(&mut runs))
}

/// `n` measured runs of one ffmpeg command (a first run warms the file cache); the median.
pub fn ff_median(args: &[String], n: usize) -> Result<Meas> {
    run_ff(args.to_vec(), Options::default())?;
    let mut runs = Vec::new();
    for _ in 0..n {
        runs.push(run_ff(args.to_vec(), Options::default())?.0);
    }
    Ok(median_of(runs))
}

pub fn ffprobe_json(path: &Path, args: &[&str]) -> Result<Value> {
    let mut c = Command::new(proc::ffprobe_bin());
    c.args(["-v", "error"]).args(args).args(["-of", "json"]).arg(path);
    let out = proc::capture(c)?;
    Ok(serde_json::from_slice(&out)?)
}

#[derive(Debug, Clone)]
pub struct VInfo {
    pub w: u32,
    pub h: u32,
    pub fps: f64,
    pub dur: f64,
    pub frames: u64,
}

pub fn vinfo(path: &Path) -> Result<VInfo> {
    let v = ffprobe_json(
        path,
        &["-select_streams", "v:0", "-show_entries", "stream=width,height,avg_frame_rate,nb_frames:format=duration"],
    )?;
    let st = &v["streams"][0];
    let fps = st["avg_frame_rate"]
        .as_str()
        .and_then(|r| {
            let (n, d) = r.split_once('/')?;
            let (n, d): (f64, f64) = (n.parse().ok()?, d.parse().ok()?);
            (d > 0.0).then_some(n / d)
        })
        .context("no frame rate")?;
    let dur: f64 = v["format"]["duration"].as_str().and_then(|d| d.parse().ok()).unwrap_or(0.0);
    let frames = st["nb_frames"].as_str().and_then(|n| n.parse().ok()).unwrap_or((dur * fps).round() as u64);
    Ok(VInfo {
        w: st["width"].as_u64().unwrap_or(0) as u32,
        h: st["height"].as_u64().unwrap_or(0) as u32,
        fps,
        dur,
        frames,
    })
}

/// Presentation times (seconds) of every video frame, sorted.
pub fn frame_times(path: &Path) -> Result<Vec<f64>> {
    let mut c = Command::new(proc::ffprobe_bin());
    c.args([
        "-v",
        "error",
        "-select_streams",
        "v:0",
        "-show_entries",
        "frame=best_effort_timestamp_time",
        "-of",
        "csv=p=0",
    ])
    .arg(path);
    let out = proc::capture(c)?;
    let mut t: Vec<f64> =
        String::from_utf8_lossy(&out).lines().filter_map(|l| l.trim().trim_end_matches(',').parse().ok()).collect();
    t.sort_by(|a, b| a.total_cmp(b));
    Ok(t)
}

/// `n` raw frames of the test picture in a pixel format, concatenated.
pub fn gen_frames(pix: &str, size: &str, n: u32) -> Result<Vec<u8>> {
    let mut c = proc::ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        &format!("testsrc2=size={size}:rate=30,noise=alls=4:allf=t"),
        "-frames:v",
        &n.to_string(),
        "-pix_fmt",
        pix,
        "-f",
        "rawvideo",
        "-",
    ]);
    let out = c.stdin(std::process::Stdio::null()).stderr(std::process::Stdio::null()).output()?;
    anyhow::ensure!(out.status.success(), "frame generation failed");
    Ok(out.stdout)
}

pub fn size_mb(p: &Path) -> f64 {
    std::fs::metadata(p).map(|m| m.len() as f64 / 1e6).unwrap_or(0.0)
}

/// The fastest of several FFmpeg settings for one job (by median wall time) and its label.
pub fn best_of(variants: &[(&str, Vec<String>)], n: usize) -> Result<(Meas, String)> {
    let mut best: Option<(Meas, String)> = None;
    for (label, args) in variants {
        let Ok(m) = ff_median(args, n) else { continue };
        if best.as_ref().is_none_or(|(b, _)| m.wall_ms < b.wall_ms) {
            best = Some((m, label.to_string()));
        }
    }
    best.context("no variant ran")
}
