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

// Paths whose Lightair code isn't there yet. Each takes what its row feeds it, so filling one
// in later changes only this file.

/// Decode every frame of the first video track; `frames` decoded, pictures kept on the GPU.
pub fn decode_meas(_: &Path) -> Res<Meas> {
    Err(not_built("reader and decoders"))
}
/// Play the file paced to real time for `secs` seconds.
pub fn playback_meas(_: &Path, _secs: f64) -> Res<Meas> {
    Err(not_built("reader pacing"))
}
/// Seek to each time (ms) and return the time per seek and the frame index shown.
pub fn scrub(_: &Path, _times_ms: &[u64]) -> Res<Vec<(f64, u64, Vec<u8>)>> {
    Err(not_built("reader seeking"))
}
pub fn filmstrip_meas(_: &Path) -> Res<Meas> {
    Err(not_built("keyframe-only decode"))
}
pub fn waveform_meas(_: &Path) -> Res<Meas> {
    Err(not_built("audio decoders"))
}
pub fn proxy_meas(_: &Path, _out: &Path) -> Res<Meas> {
    Err(not_built("proxy writer"))
}
pub fn export_meas(_preset: &str, _out: &Path) -> Res<Meas> {
    Err(not_built("export"))
}
pub fn gif_meas(_out: &Path) -> Res<Meas> {
    Err(not_built("GIF export"))
}
pub fn mix_meas(_inputs: &[&Path]) -> Res<(Meas, Vec<f32>)> {
    Err(not_built("mix"))
}
pub fn resample(_input: &Path, _to_rate: u32) -> Res<Vec<f32>> {
    Err(not_built("resampler"))
}
pub fn sound_start_ms(_: &Path) -> Res<f64> {
    Err(not_built("mix and audio decoders"))
}
/// The A/V offset in ms: audio click time minus video flash time.
pub fn avsync_offset_ms(_: &Path) -> Res<f64> {
    Err(not_built("reader and decoders"))
}
/// The first frame as RGBA (width, height, bytes).
pub fn first_frame_rgba(_: &Path) -> Res<(u32, u32, Vec<u8>)> {
    Err(not_built("reader and decoders"))
}
/// SHA-256 text of the decoded YUV of the first video track.
pub fn decode_hash(_: &Path) -> Res<String> {
    Err(not_built("decoders"))
}
