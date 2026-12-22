//! Made-up media, read through a backend of the tests' own (`media::set_backend`), so nothing
//! here needs a file. A "file" says what it is by its name:
//!
//! Sound:
//! - `<level>.dc`: four seconds of that constant level.
//! - `<left>_<right>.lr`: four seconds of a constant level on each side.
//! - `<amplitude>@<hz>.sine`: ten seconds of a sine.
//! - `<name>.peaky`: eight seconds of a quiet hum with a loud click every half second (the hardest
//!   sound to normalise: its peaks are far above its loudness).
//! - `<offset ms>.bursts`: twenty seconds of a loudness that jumps about (blocks of 40–400 ms),
//!   the same pattern for every file, each file starting `offset` ms into it: microphones of
//!   one moment that started recording at different times.
//! - `*.wav`: a real file, as `sound::write_wav` writes them (what the offline effects make).
//!
//! Pictures (four seconds, 320×180, 30 fps, silent):
//! - `<rrggbb>.solid`: one colour.
//! - `<level>.cam`: mid-grey, with sound: that constant level (a camera with its own sound).
//! - `greenscreen.key`: green, with a red box over its middle half.
//! - `blackwhite.key`: the left half black, the right half white.
//! - `bands.grade`: three upright bands, black, mid-grey (128) and white.
//! - `patch.track` (two seconds): a textured patch 40 pixels square moving right and down over a
//!   textured background that drifts left. [`patch_centre`] says where the patch is.
//! - `<name>.clock`: a grey that says the time, a level every 20 ms (0 at the start, 199 at the
//!   end).
//! - `<name>.faces`: fine upright grey stripes, with a face of fine red and cyan stripes over
//!   [`FACE`]. From 1000 to 1500 ms the face is turned away (its stripes green and magenta), and
//!   [`find_faces`] doesn't know it. By its name: `crowd…` has forty faces, `unfindable…` stops the
//!   finder, `cutshort…` can only be read for its first second.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Once};

use lightair_render::media::{self, Backend, Contents, MediaError, Probe, VideoReader};

/// Sets this program's backend and gives offline sound a cache of its own (emptied once per
/// run, so nothing made by an earlier run is found).
pub fn install() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let cache = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("editor-sound-cache");
        let _ = std::fs::remove_dir_all(&cache);
        std::fs::create_dir_all(&cache).unwrap();
        lightair_render::sound::set_cache(cache);
        media::set_backend(Arc::new(Made));
    });
}

struct Made;

enum Kind {
    Dc(f32),
    Lr(f32, f32),
    Sine(f32, f32),
    Peaky,
    Bursts(u64),
    Wav,
    Solid([u8; 3]),
    Cam(f32),
    GreenScreen,
    BlackWhite,
    Bands,
    Patch,
    Clock,
    Faces(Trouble),
}

/// What's wrong with a `.faces` file.
#[derive(Clone, Copy, PartialEq)]
enum Trouble {
    None,
    Crowd,
    Unfindable,
    CutShort,
}

/// Where the face of a `.faces` picture is (pixels of 320×180): left, top, right, bottom.
pub const FACE: [u32; 4] = [128, 56, 192, 120];

const RED: [u8; 3] = [255, 0, 0];
/// The top left pixel of a picture the finder stops on, or finds a crowd in.
const STOPS: [u8; 3] = [1, 2, 3];
const CROWD: [u8; 3] = [3, 2, 1];

/// A face finder for `.faces` pictures (BGRA): the box round their pure red.
pub fn find_faces(bgra: &mut [u8], w: usize, h: usize, stride: usize) -> Option<Vec<[f32; 4]>> {
    let at = |x: usize, y: usize| {
        let i = y * stride + x * 4;
        [bgra[i + 2], bgra[i + 1], bgra[i]]
    };
    match at(0, 0) {
        STOPS => return None,
        CROWD => return Some((0..40).map(|i| [i as f32 / 40.0, 0.5, 0.01, 0.01]).collect()),
        _ => {}
    }
    let (mut l, mut t, mut r, mut b) = (w, h, 0, 0);
    for y in 0..h {
        for x in (0..w).filter(|x| at(*x, y) == RED) {
            (l, t, r, b) = (l.min(x), t.min(y), r.max(x + 1), b.max(y + 1));
        }
    }
    let (w, h) = (w as f32, h as f32);
    Some(if r > l { vec![[l as f32 / w, t as f32 / h, (r - l) as f32 / w, (b - t) as f32 / h]] } else { Vec::new() })
}

fn kind(path: &Path) -> Result<Kind, MediaError> {
    let bad = || MediaError::Unreadable(path.into());
    let stem = path.file_stem().and_then(|s| s.to_str()).ok_or_else(bad)?;
    let ext = path.extension().and_then(|s| s.to_str()).ok_or_else(bad)?;
    Ok(match (ext, stem) {
        ("dc", s) => Kind::Dc(s.parse().map_err(|_| bad())?),
        ("lr", s) => {
            let (l, r) = s.split_once('_').ok_or_else(bad)?;
            Kind::Lr(l.parse().map_err(|_| bad())?, r.parse().map_err(|_| bad())?)
        }
        ("sine", s) => {
            let (a, hz) = s.split_once('@').ok_or_else(bad)?;
            Kind::Sine(a.parse().map_err(|_| bad())?, hz.parse().map_err(|_| bad())?)
        }
        ("peaky", _) => Kind::Peaky,
        ("bursts", s) => Kind::Bursts(s.parse().map_err(|_| bad())?),
        ("wav", _) => Kind::Wav,
        ("solid", s) => {
            let v = u32::from_str_radix(s, 16).map_err(|_| bad())?;
            Kind::Solid([(v >> 16) as u8, (v >> 8) as u8, v as u8])
        }
        ("cam", s) => Kind::Cam(s.parse().map_err(|_| bad())?),
        ("key", "greenscreen") => Kind::GreenScreen,
        ("key", "blackwhite") => Kind::BlackWhite,
        ("grade", "bands") => Kind::Bands,
        ("track", "patch") => Kind::Patch,
        ("clock", _) => Kind::Clock,
        ("faces", s) if s.starts_with("crowd") => Kind::Faces(Trouble::Crowd),
        ("faces", s) if s.starts_with("unfindable") => Kind::Faces(Trouble::Unfindable),
        ("faces", s) if s.starts_with("cutshort") => Kind::Faces(Trouble::CutShort),
        ("faces", _) => Kind::Faces(Trouble::None),
        _ => return Err(bad()),
    })
}

impl Kind {
    fn duration_ms(&self) -> u64 {
        match self {
            Kind::Dc(_) => 4_000,
            Kind::Sine(..) => 10_000,
            Kind::Peaky => 8_000,
            Kind::Bursts(_) => 20_000,
            Kind::Wav => 0,
            Kind::Patch => 2_000,
            _ => 4_000,
        }
    }

    fn size(&self) -> (u32, u32) {
        (320, 180)
    }

    fn is_picture(&self) -> bool {
        matches!(
            self,
            Kind::Solid(_)
                | Kind::Cam(_)
                | Kind::GreenScreen
                | Kind::BlackWhite
                | Kind::Bands
                | Kind::Patch
                | Kind::Clock
                | Kind::Faces(_)
        )
    }

    /// The sound at `t` seconds (both channels the same).
    fn sample(&self, t: f64) -> f32 {
        match *self {
            Kind::Dc(v) | Kind::Cam(v) => v,
            Kind::Sine(a, hz) => a * (std::f64::consts::TAU * hz as f64 * t).sin() as f32,
            Kind::Peaky => {
                let hum = 0.01 * (std::f64::consts::TAU * 220.0 * t).sin() as f32;
                // a click: a 2 ms burst at 3 kHz, every half second
                let into = t % 0.5;
                let click =
                    if into < 0.002 { 0.9 * (std::f64::consts::TAU * 3_000.0 * into).sin() as f32 } else { 0.0 };
                hum + click
            }
            Kind::Bursts(offset) => burst_level(offset as f64 / 1000.0 + t),
            _ => 0.0,
        }
    }
}

/// The bursts' shared pattern: a level for each block of 40–400 ms, from a fixed sequence.
fn burst_level(t: f64) -> f32 {
    let mut seed: u64 = 0x2545_F491_4F6C_DD1D;
    let mut next = || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    let mut at = 0.0;
    loop {
        let len = 0.04 + (next() % 360) as f64 / 1000.0;
        let level = (next() % 1000) as f32 / 1000.0;
        if t < at + len {
            return level;
        }
        at += len;
    }
}

/// A WAV as `sound::write_wav` writes it (stereo f32), resampled to `rate` and mixed down to
/// `channels`.
fn read_wav(path: &Path, rate: u32, channels: u32) -> Result<Vec<f32>, MediaError> {
    let bytes = std::fs::read(path).map_err(|_| MediaError::Unreadable(path.into()))?;
    let file_rate = u32::from_le_bytes(bytes[24..28].try_into().unwrap());
    let stereo: Vec<f32> = bytes[44..].as_chunks::<4>().0.iter().map(|b| f32::from_le_bytes(*b)).collect();
    let frames = stereo.len() / 2;
    let out_frames = (frames as u64 * rate as u64 / file_rate as u64) as usize;
    let mut out = Vec::with_capacity(out_frames * channels as usize);
    for i in 0..out_frames {
        let at = i as f64 * file_rate as f64 / rate as f64;
        let j = (at as usize).min(frames - 1);
        let (l, r) = (stereo[j * 2], stereo[j * 2 + 1]);
        if channels == 1 {
            out.push((l + r) / 2.0);
        } else {
            out.extend([l, r]);
        }
    }
    Ok(out)
}

/// Where the patch's centre is at `t_ms` of `patch.track` (fractions of the picture).
pub fn patch_centre(t_ms: u64) -> (f32, f32) {
    let s = t_ms as f32 / 1000.0;
    (0.3 + 0.2 * s, 0.35 + 0.1 * s)
}

/// A texture: a value 0..255 for each cell of a 4-pixel grid, from a hash.
fn texture(x: i64, y: i64, salt: u64) -> u8 {
    let mut h = (x.div_euclid(4) as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15)
        ^ (y.div_euclid(4) as u64).wrapping_mul(0xC2B2_AE3D_27D4_EB4F)
        ^ salt;
    h ^= h >> 29;
    h = h.wrapping_mul(0xBF58_476D_1CE4_E5B9);
    h ^= h >> 32;
    (h & 255) as u8
}

impl Kind {
    /// The picture at `t_ms`, RGBA at `size`.
    fn picture(&self, t_ms: u64, size: (u32, u32)) -> Vec<u8> {
        let (w, h) = size;
        let mut out = Vec::with_capacity((w * h * 4) as usize);
        let native = self.size();
        for y in 0..h {
            for x in 0..w {
                let (u, v) = ((x as f32 + 0.5) / w as f32, (y as f32 + 0.5) / h as f32);
                let rgb = match *self {
                    Kind::Solid(c) => c,
                    Kind::Cam(_) => [128, 128, 128],
                    Kind::GreenScreen if (0.25..0.75).contains(&u) && (0.25..0.75).contains(&v) => [255, 0, 0],
                    Kind::GreenScreen => [0, 255, 0],
                    Kind::BlackWhite if u < 0.5 => [0, 0, 0],
                    Kind::BlackWhite => [255, 255, 255],
                    Kind::Bands if u < 1.0 / 3.0 => [0, 0, 0],
                    Kind::Bands if u < 2.0 / 3.0 => [128, 128, 128],
                    Kind::Bands => [255, 255, 255],
                    Kind::Patch => {
                        let (px, py) = ((u * native.0 as f32) as i64, (v * native.1 as f32) as i64);
                        let (cx, cy) = patch_centre(t_ms);
                        let (cx, cy) = ((cx * native.0 as f32) as i64, (cy * native.1 as f32) as i64);
                        if (px - cx).abs() < 20 && (py - cy).abs() < 20 {
                            let g = texture(px - cx, py - cy, 7);
                            [g, 255 - g, g / 2]
                        } else {
                            let drift = (t_ms as i64) / 50;
                            let g = texture(px + drift, py, 99) / 2;
                            [g, g, g]
                        }
                    }
                    Kind::Clock => [(t_ms / 20) as u8; 3],
                    Kind::Faces(Trouble::Unfindable) if (x, y) == (0, 0) => STOPS,
                    Kind::Faces(Trouble::Crowd) if (x, y) == (0, 0) => CROWD,
                    Kind::Faces(_) => {
                        let (px, py) = ((u * native.0 as f32) as u32, (v * native.1 as f32) as u32);
                        let [l, t, r, b] = FACE;
                        let face = (l..r).contains(&px) && (t..b).contains(&py);
                        let away = (1_000..1_500).contains(&t_ms);
                        match (face, away, px / 2 % 2 == 0) {
                            (false, _, true) => [40; 3],
                            (false, _, false) => [200; 3],
                            (true, false, true) => RED,
                            (true, false, false) => [0, 255, 255],
                            (true, true, true) => [0, 255, 0],
                            (true, true, false) => [255, 0, 255],
                        }
                    }
                    _ => [0, 0, 0],
                };
                out.extend([rgb[0], rgb[1], rgb[2], 255]);
            }
        }
        out
    }
}

struct Frames {
    kind: Kind,
    size: (u32, u32),
    start: u64,
    step: f64,
    read: u64,
}

impl VideoReader for Frames {
    fn next_ms(&self) -> u64 {
        self.start + (self.read as f64 * self.step) as u64
    }

    fn next(&mut self, buf: &mut Vec<u8>) -> bool {
        let t = self.next_ms();
        let end = if matches!(self.kind, Kind::Faces(Trouble::CutShort)) { 1_000 } else { self.kind.duration_ms() };
        if t >= end {
            return false;
        }
        self.read += 1;
        *buf = self.kind.picture(t, self.size);
        true
    }
}

impl Backend for Made {
    fn contents(&self, path: &Path) -> Result<Contents, MediaError> {
        let k = kind(path)?;
        let (width, height) = if k.is_picture() { k.size() } else { (0, 0) };
        let duration_ms = match k {
            Kind::Wav => (read_wav(path, 1_000, 1)?.len()) as u64,
            _ => k.duration_ms(),
        };
        let audio = !k.is_picture() || matches!(k, Kind::Cam(_));
        Ok(Contents { video: k.is_picture(), audio, still: false, width, height, duration_ms })
    }

    fn probe(&self, path: &Path) -> Result<Probe, MediaError> {
        let k = kind(path)?;
        let (width, height) = k.size();
        Ok(Probe { width, height, fps: 30.0, duration_ms: k.duration_ms() })
    }

    fn video(
        &self,
        path: &Path,
        start_ms: u64,
        fps: f64,
        size: (u32, u32),
    ) -> Result<Box<dyn VideoReader>, MediaError> {
        let kind = kind(path)?;
        if !kind.is_picture() {
            return Err(MediaError::Unreadable(path.into()));
        }
        Ok(Box::new(Frames { kind, size, start: start_ms, step: 1000.0 / fps, read: 0 }))
    }

    fn audio(&self, path: &Path, _track: Option<u32>, rate: u32, channels: u32) -> Result<Vec<f32>, MediaError> {
        let k = kind(path)?;
        if let Kind::Wav = k {
            return read_wav(path, rate, channels);
        }
        if k.is_picture() && !matches!(k, Kind::Cam(_)) {
            return Err(MediaError::Unreadable(path.into()));
        }
        let frames = (k.duration_ms() * rate as u64 / 1000) as usize;
        let mut out = Vec::with_capacity(frames * channels as usize);
        for i in 0..frames {
            match k {
                Kind::Lr(l, r) if channels == 2 => out.extend([l, r]),
                _ => {
                    let v = k.sample(i as f64 / rate as f64);
                    out.extend(std::iter::repeat_n(v, channels as usize));
                }
            }
        }
        Ok(out)
    }
}
