//! Lightair's side of every path. Each is a function that says "not built yet" until the
//! Lightair code exists; as the pieces of `lightair-media` land, the matching function is filled
//! in and the row turns from "pending" into numbers. Without the `lightair` feature (the build
//! of `lightair-media` was broken, or `--no-default-features`), every function says so.

use std::path::Path;

use crate::proc::Meas;

pub type Res<T> = Result<T, String>;

/// What a probe reports, in the terms the bench compares with `ffprobe`'s.
#[derive(Debug, Clone, Default)]
pub struct Facts {
    pub duration_s: f64,
    pub width: u32,
    pub height: u32,
    #[allow(dead_code)]
    pub fps: Option<f64>,
    pub video_tracks: usize,
    pub audio_tracks: usize,
    pub audio_titles: Vec<String>,
}

#[cfg(not(feature = "lightair"))]
pub fn not_built(what: &str) -> String {
    format!("{what} not built yet")
}

#[cfg(feature = "lightair")]
mod real {
    use super::*;
    use crate::proc::self_cpu_ms;
    use lightair_media::{TrackKind, demux, probe};
    use std::time::Instant;

    pub fn facts(path: &Path) -> Res<Facts> {
        let info = probe(path).map_err(|e| e.to_string())?;
        let mut f = Facts { duration_s: info.duration_ns as f64 / 1e9, ..Default::default() };
        if let Some((w, h)) = info.still {
            f.width = w;
            f.height = h;
        }
        for t in &info.tracks {
            match t.kind {
                TrackKind::Video => {
                    f.video_tracks += 1;
                    if let (Some(v), 1) = (&t.video, f.video_tracks) {
                        f.width = v.width;
                        f.height = v.height;
                        f.fps = v.frame_rate.map(|r| r.as_f64());
                    }
                }
                TrackKind::Audio => {
                    f.audio_tracks += 1;
                    f.audio_titles.push(t.title.clone().unwrap_or_default());
                }
                _ => {}
            }
        }
        Ok(f)
    }

    /// Mean per probe over `iters` probes in this process (the file stays in the page cache, as
    /// it does for `ffprobe`'s runs).
    pub fn probe_meas(path: &Path, iters: u32) -> Res<Meas> {
        probe(path).map_err(|e| e.to_string())?;
        let (cpu0, t0) = (self_cpu_ms(), Instant::now());
        for _ in 0..iters {
            let _ = std::hint::black_box(probe(path));
        }
        let wall = t0.elapsed().as_secs_f64() * 1000.0 / iters as f64;
        let cpu = (self_cpu_ms() - cpu0) / iters as f64;
        Ok(Meas {
            wall_ms: wall,
            cpu_ms: cpu,
            rss_mb: crate::proc::self_rss_mb(),
            work: None,
            note: format!("in-process, mean of {iters}"),
        })
    }

    /// Reads every packet of every track.
    pub fn demux_meas(path: &Path) -> Res<Meas> {
        let (cpu0, t0) = (self_cpu_ms(), Instant::now());
        let mut d = demux::open(path).map_err(|e| e.to_string())?;
        let mut n = 0u64;
        while let Some(_p) = d.read().map_err(|e| e.to_string())? {
            n += 1;
        }
        Ok(Meas {
            wall_ms: t0.elapsed().as_secs_f64() * 1000.0,
            cpu_ms: self_cpu_ms() - cpu0,
            rss_mb: crate::proc::self_rss_mb(),
            work: Some(n as f64),
            note: "packets".into(),
        })
    }
}

#[cfg(feature = "lightair")]
pub use real::*;

#[cfg(not(feature = "lightair"))]
pub fn facts(_: &Path) -> Res<Facts> {
    Err("lightair-media not linked into this bench build".into())
}
#[cfg(not(feature = "lightair"))]
pub fn probe_meas(_: &Path, _: u32) -> Res<Meas> {
    Err("lightair-media not linked into this bench build".into())
}
#[cfg(not(feature = "lightair"))]
pub fn demux_meas(_: &Path) -> Res<Meas> {
    Err("lightair-media not linked into this bench build".into())
}

// Video and sound paths: `lightair_real.rs` (the `lightair` feature), or "not linked" without it.

/// One seek of the scrub row.
pub struct Seek {
    /// Until the exact frame is in hand (a GPU picture counts), a cold seek.
    pub ready_ms: f64,
    /// The process's CPU time over that seek, and its peak memory.
    pub cpu_ms: f64,
    pub rss_mb: f64,
    /// The same seek asked again straight after (the picture is in the reader's cache).
    pub cached_ms: f64,
    /// Until the same frame is RGBA at the scrub size in memory (the Editor's `frame_at`).
    pub rgba_ms: f64,
    /// The index of the frame shown, among the frame times given.
    pub index: u64,
    /// The shown frame's presentation time in ms, in the edited timeline.
    pub time_ms: f64,
    /// The luma plane of the frame decoded on the CPU, row by row with no padding (16-bit\n    /// little-endian samples, 10 bits in the low bits, when `luma_wide`).
    pub luma: Vec<u8>,
    pub luma_wide: bool,
}

/// One loudness normalisation of a program, measured by the bench's own meter.
pub struct LoudnessRun {
    pub lufs: f64,
    pub true_peak_db: f64,
    /// What Lightair's meter said of the program before it was brought to the target.
    pub before_lufs: Option<f32>,
    pub before_tp: f32,
    pub limited: bool,
}

#[cfg(feature = "lightair")]
pub use crate::lightair_real::*;

#[cfg(not(feature = "lightair"))]
mod unlinked {
    use super::*;
    const NO: &str = "lightair-media not linked into this bench build";
    pub fn decode_meas(_: &Path) -> Res<Meas> {
        Err(NO.into())
    }
    pub fn playback_meas(_: &Path, _: f64) -> Res<Meas> {
        Err(NO.into())
    }
    pub fn scrub(_: &Path, _: &[u64], _: &[f64], _: (u32, u32)) -> Res<Vec<Seek>> {
        Err(NO.into())
    }
    pub fn filmstrip_meas(_: &Path) -> Res<Meas> {
        Err(NO.into())
    }
    pub fn waveform_meas(_: &Path) -> Res<Meas> {
        Err(NO.into())
    }
    pub fn mix_meas(_: &[&Path]) -> Res<(Meas, Vec<f32>)> {
        Err(NO.into())
    }
    pub fn sound_start(_: &Path) -> Res<(f64, f64)> {
        Err(NO.into())
    }
    pub fn avsync_offset_ms(_: &Path) -> Res<f64> {
        Err(NO.into())
    }
    pub fn resample(_: &Path, _: u32) -> Res<Vec<f32>> {
        Err(NO.into())
    }
    pub fn loudness_run(_: &Path, _: f32) -> Res<LoudnessRun> {
        Err(NO.into())
    }
    pub fn first_frame_rgba(_: &Path) -> Res<(u32, u32, Vec<u8>)> {
        Err(NO.into())
    }
    pub fn decode_hash(_: &Path) -> Res<String> {
        Err(NO.into())
    }
    pub fn decode_hash_soft(_: &Path) -> Option<String> {
        None
    }
    pub fn decode_raw(_: &Path, _: bool, _: usize) -> Res<Vec<u8>> {
        Err(NO.into())
    }
}
#[cfg(not(feature = "lightair"))]
pub use unlinked::*;

// The export agent's paths: `lightair_export.rs` (the `lightair` feature).

#[cfg(feature = "lightair")]
#[path = "lightair_export.rs"]
mod export_real;
#[cfg(feature = "lightair")]
pub use export_real::{export_meas, gif_meas, proxy_meas};

#[cfg(not(feature = "lightair"))]
pub fn proxy_meas(_: &Path, _out: &Path) -> Res<Meas> {
    Err(not_built("lightair-render in this bench build (the proxy maker)"))
}
#[cfg(not(feature = "lightair"))]
pub fn export_meas(_preset: &str, _out: &Path) -> Res<Meas> {
    Err(not_built("lightair-render in this bench build (the export writer)"))
}
#[cfg(not(feature = "lightair"))]
pub fn gif_meas(_out: &Path) -> Res<Meas> {
    Err(not_built("lightair-render in this bench build (the GIF writer)"))
}
