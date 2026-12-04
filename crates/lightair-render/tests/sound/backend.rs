//! Made-up sound, worked out for any rate and any stretch (so an hour in costs nothing). A
//! "file" says what it is by its name:
//!
//! - `<amplitude>@<hz>.sine`: twenty seconds of a sine, both channels.
//! - `<ms>.impulse`: two hours of silence with one sample of 1.0 at that time (a multiple of
//!   10 ms, so it falls on a whole sample at 44.1 and 48 kHz).
//! - `<level>.dc`: four seconds of that constant level.
//! - `ramp.ramp`: ten seconds, left the time in tenths of the length, right its negative.
//! - `click.peaky`: eight seconds of a quiet hum with a loud 3 kHz click every half second.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Once};

use lightair_render::media::{self, Backend, Contents, MediaError, Probe, VideoReader};

pub fn install() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let cache = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("sound-test-cache");
        let _ = std::fs::remove_dir_all(&cache);
        std::fs::create_dir_all(&cache).unwrap();
        lightair_render::sound::set_cache(cache);
        media::set_backend(Arc::new(Made));
    });
}

struct Made;

enum Kind {
    Sine(f64, f64),
    Impulse(u64),
    Dc(f32),
    Ramp,
    Peaky,
}

fn kind(path: &Path) -> Result<Kind, MediaError> {
    let bad = || MediaError::Unreadable(path.into());
    let stem = path.file_stem().and_then(|s| s.to_str()).ok_or_else(bad)?;
    let ext = path.extension().and_then(|s| s.to_str()).ok_or_else(bad)?;
    Ok(match ext {
        "sine" => {
            let (a, hz) = stem.split_once('@').ok_or_else(bad)?;
            Kind::Sine(a.parse().map_err(|_| bad())?, hz.parse().map_err(|_| bad())?)
        }
        "impulse" => Kind::Impulse(stem.parse().map_err(|_| bad())?),
        "dc" => Kind::Dc(stem.parse().map_err(|_| bad())?),
        "ramp" => Kind::Ramp,
        "peaky" => Kind::Peaky,
        _ => return Err(bad()),
    })
}

impl Kind {
    fn duration_ms(&self) -> u64 {
        match self {
            Kind::Sine(..) => 20_000,
            Kind::Impulse(_) => 7_200_000,
            Kind::Dc(_) => 4_000,
            Kind::Ramp => 10_000,
            Kind::Peaky => 8_000,
        }
    }

    /// Frame `k` at `rate`: left and right.
    fn frame(&self, k: u64, rate: u32) -> (f32, f32) {
        let t = k as f64 / rate as f64;
        match *self {
            Kind::Sine(a, hz) => {
                let v = (a * (std::f64::consts::TAU * hz * t).sin()) as f32;
                (v, v)
            }
            Kind::Impulse(ms) => {
                let v = if k * 1000 == ms * rate as u64 { 1.0 } else { 0.0 };
                (v, v)
            }
            Kind::Dc(v) => (v, v),
            Kind::Ramp => {
                let v = (t / 10.0) as f32;
                (v, -v)
            }
            Kind::Peaky => {
                let hum = 0.01 * (std::f64::consts::TAU * 220.0 * t).sin();
                let into = t % 0.5;
                let click = if into < 0.002 { 0.9 * (std::f64::consts::TAU * 3_000.0 * into).sin() } else { 0.0 };
                let v = (hum + click) as f32;
                (v, v)
            }
        }
    }

    fn range(&self, rate: u32, channels: u32, from: u64, frames: usize) -> Vec<f32> {
        let total = self.duration_ms() * rate as u64 / 1000;
        let end = (from + frames as u64).min(total);
        let mut out = Vec::with_capacity(frames * channels as usize);
        for k in from..end.max(from) {
            let (l, r) = self.frame(k, rate);
            if channels == 1 {
                out.push(0.5 * (l + r));
            } else {
                out.extend([l, r]);
            }
        }
        out
    }
}

impl Backend for Made {
    fn contents(&self, path: &Path) -> Result<Contents, MediaError> {
        let k = kind(path)?;
        Ok(Contents { video: false, audio: true, still: false, width: 0, height: 0, duration_ms: k.duration_ms() })
    }

    fn probe(&self, path: &Path) -> Result<Probe, MediaError> {
        Err(MediaError::Unreadable(path.into()))
    }

    fn video(&self, path: &Path, _: u64, _: f64, _: (u32, u32)) -> Result<Box<dyn VideoReader>, MediaError> {
        Err(MediaError::Unreadable(path.into()))
    }

    fn audio(&self, path: &Path, _: Option<u32>, rate: u32, channels: u32) -> Result<Vec<f32>, MediaError> {
        let k = kind(path)?;
        if matches!(k, Kind::Impulse(_)) {
            panic!("a two-hour source is never read whole");
        }
        Ok(k.range(rate, channels, 0, (k.duration_ms() * rate as u64 / 1000) as usize))
    }

    fn audio_range(
        &self,
        path: &Path,
        _: Option<u32>,
        rate: u32,
        channels: u32,
        from: u64,
        frames: usize,
    ) -> Result<Vec<f32>, MediaError> {
        Ok(kind(path)?.range(rate, channels, from, frames))
    }
}
