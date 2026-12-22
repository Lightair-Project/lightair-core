//! Reading media through a [`Backend`]: Lightair's own reader ([`crate::native::NativeBackend`])
//! unless the app sets another with [`set_backend`] (a phone's, over its platform's decoders; a
//! test's, with made frames). What a file holds, its frames in time order, one frame, its sound,
//! thumbnails along it. A file nothing reads gives an error carrying the reason
//! ([`crate::unreadable`] says why for the person).

use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

#[derive(Debug, thiserror::Error)]
pub enum MediaError {
    #[error("couldn't read {0}")]
    Unreadable(PathBuf),
    #[error("{0}")]
    Io(#[from] std::io::Error),
    #[error("{0}")]
    Failed(String),
    #[error("voice isolation: {0}")]
    Isolation(String),
}

/// Where media are read from: what a file holds, its frames in time order, its sound.
pub trait Backend: Send + Sync {
    /// What a file holds (video, sound, a still), its size and length.
    fn contents(&self, path: &Path) -> Result<Contents, MediaError>;
    /// A video's size, frame rate and length.
    fn probe(&self, path: &Path) -> Result<Probe, MediaError>;
    /// The names of a file's audio tracks (none known: empty).
    fn audio_tracks(&self, _path: &Path) -> Vec<String> {
        Vec::new()
    }
    /// A video's frames from `start_ms`, one every `1000 / fps` ms (a frame held or skipped where
    /// the file's own rate differs), RGBA at `size`.
    fn video(&self, path: &Path, start_ms: u64, fps: f64, size: (u32, u32))
    -> Result<Box<dyn VideoReader>, MediaError>;
    /// One frame at `t_ms`, RGBA at `size` (a still's only frame at 0).
    fn frame_at(&self, path: &Path, t_ms: u64, size: (u32, u32)) -> Result<Vec<u8>, MediaError> {
        let mut v = self.video(path, t_ms, 30.0, size)?;
        let mut buf = Vec::new();
        if v.next(&mut buf) { Ok(buf) } else { Err(MediaError::Unreadable(path.to_path_buf())) }
    }
    /// One of a file's audio tracks (`None`: its first), decoded: interleaved f32 with `channels`
    /// at `rate`.
    fn audio(&self, path: &Path, track: Option<u32>, rate: u32, channels: u32) -> Result<Vec<f32>, MediaError>;
    /// A stretch of an audio track: `frames` frames from frame `from` (both at `rate`), decoded
    /// as [`Backend::audio`] does; shorter where the track ends. For long sources read in pieces as
    /// they're played. By default the whole track is decoded and cut.
    fn audio_range(
        &self,
        path: &Path,
        track: Option<u32>,
        rate: u32,
        channels: u32,
        from: u64,
        frames: usize,
    ) -> Result<Vec<f32>, MediaError> {
        let all = self.audio(path, track, rate, channels)?;
        let c = channels as usize;
        let start = (from as usize * c).min(all.len());
        Ok(all[start..(start + frames * c).min(all.len())].to_vec())
    }
    /// Thumbnails along a video, one every `every_ms` from its start: BGRA at `size`, in order.
    /// `keyframes`: from its sync samples only (quick; fewer than asked when it has too few);
    /// otherwise its frames at that rate. By default read through [`Backend::video`].
    fn thumbnails(
        &self,
        path: &Path,
        every_ms: u64,
        size: (u32, u32),
        _keyframes: bool,
    ) -> Result<Vec<Vec<u8>>, MediaError> {
        let mut v = self.video(path, 0, 1000.0 / every_ms.max(1) as f64, size)?;
        let mut out = Vec::new();
        let mut buf = Vec::new();
        while v.next(&mut buf) {
            let mut f = std::mem::take(&mut buf);
            for p in f.as_chunks_mut::<4>().0 {
                p.swap(0, 2);
            }
            out.push(f);
        }
        Ok(out)
    }
}

/// A video's frames in time order, from a [`Backend`].
pub trait VideoReader: Send {
    /// The source time of the next frame.
    fn next_ms(&self) -> u64;
    /// The next frame into `buf` (RGBA, the size asked for); false at the end.
    fn next(&mut self, buf: &mut Vec<u8>) -> bool;
    /// The next frame as the reader has it: RGBA bytes by default; on macOS and iOS a reader
    /// may hand over the decoder's own IOSurface-backed buffer instead (drawn with no copy).
    /// `None` at the end.
    fn next_picture(&mut self) -> Option<Picture> {
        let mut buf = Vec::new();
        self.next(&mut buf).then_some(Picture::Rgba(buf))
    }
    /// Reads from `start_ms` from now on, keeping what it has open (its decoder, what it has
    /// decoded); false when it can't (it's opened again instead).
    fn seek(&mut self, _start_ms: u64) -> bool {
        false
    }
}

/// A decoded frame: RGBA bytes, or (macOS, iOS) an IOSurface-backed pixel buffer the compositor
/// draws as it is.
#[derive(Clone)]
pub enum Picture {
    Rgba(Vec<u8>),
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    Buffer(crate::texture::PixelBuffer),
    /// A texture on the shared device (see [`crate::compose::Pixels::Texture`]).
    Texture(wgpu::Texture),
}

impl Picture {
    /// Its pixels as RGBA bytes (read back from a buffer).
    pub fn rgba(&self) -> std::borrow::Cow<'_, [u8]> {
        match self {
            Picture::Rgba(b) => std::borrow::Cow::Borrowed(b),
            #[cfg(any(target_os = "macos", target_os = "ios"))]
            Picture::Buffer(b) => std::borrow::Cow::Owned(b.rgba().unwrap_or_default()),
            Picture::Texture(t) => std::borrow::Cow::Owned(crate::compose::read_texture(t).unwrap_or_default()),
        }
    }

    /// A buffer the decoder holds (keeping many of them would stall it).
    fn is_buffer(&self) -> bool {
        !matches!(self, Picture::Rgba(_))
    }
}

/// The backend set with [`set_backend`]; Lightair's own reader until then.
static BACKEND: RwLock<Option<Arc<dyn Backend>>> = RwLock::new(None);

/// Reads media through `backend` from now on, for the whole process (one app, one platform).
pub fn set_backend(backend: Arc<dyn Backend>) {
    *BACKEND.write().unwrap_or_else(|e| e.into_inner()) = Some(backend);
}

/// The backend media are read through: the one set, else Lightair's own reader; with the objects
/// of a shared video ([`crate::slots`]) read as videos of their own.
pub fn backend() -> Arc<dyn Backend> {
    let set = BACKEND.read().unwrap_or_else(|e| e.into_inner()).clone();
    Arc::new(crate::slots::Slots(set.unwrap_or_else(|| Arc::new(crate::native::NativeBackend))))
}

/// A video's size, frame rate and length.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Probe {
    pub width: u32,
    pub height: u32,
    pub fps: f64,
    pub duration_ms: u64,
}

/// A video's size, frame rate and length (through the [`backend`]).
pub fn probe(path: &Path) -> Result<Probe, MediaError> {
    backend().probe(path)
}

/// A video read in time order, at one size: the frame for a time, reading ahead from where it
/// is and starting again only for a jump (back, or far ahead).
pub struct Stream {
    path: PathBuf,
    size: (u32, u32),
    fps: f64,
    dec: Option<Decoder>,
    /// The frames read lately, in time order (the last is the current one): scrubbing back
    /// finds them here.
    recent: std::collections::VecDeque<(u64, Picture)>,
    keep: usize,
    /// The time of the current frame.
    at: Option<u64>,
    /// Reading starts at a multiple of this (ms).
    step_ms: u64,
}

/// What a stream keeps of the frames it read lately.
const RECENT_BYTES: usize = 160 << 20;
/// What a stream keeps of a decoder's own buffers (they come from its pool: keeping many
/// would hold it up).
const RECENT_BUFFERS: usize = 6;

impl Stream {
    pub fn new(path: &Path, size: (u32, u32), fps: f64) -> Stream {
        let keep = (RECENT_BYTES / (size.0 as usize * size.1 as usize * 4).max(1)).clamp(4, 150);
        Stream {
            path: path.to_path_buf(),
            size,
            fps,
            dec: None,
            recent: Default::default(),
            keep,
            at: None,
            step_ms: 1,
        }
    }

    /// Starts reading only where a frame of a file that begins at 0 falls on a whole millisecond, so a
    /// jump shows the very frame reading from the start does, never the one before it.
    pub fn on_grid(mut self) -> Stream {
        let whole = |ms: &u64| {
            let frames = *ms as f64 * self.fps / 1000.0;
            frames > 0.5 && (frames - frames.round()).abs() < 1e-6
        };
        self.step_ms = (1..=1000).find(whole).unwrap_or(1);
        self
    }

    pub fn size(&self) -> (u32, u32) {
        self.size
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The rate frames are read at.
    pub fn fps(&self) -> f64 {
        self.fps
    }

    /// The frame at `ms` of the video, as RGBA bytes.
    pub fn frame(&mut self, ms: u64) -> Option<std::borrow::Cow<'_, [u8]>> {
        self.picture(ms).map(Picture::rgba)
    }

    /// The frame at `ms` of the video, as the decoder gave it.
    pub fn picture(&mut self, ms: u64) -> Option<&Picture> {
        let frame = (1000.0 / self.fps) as u64;
        // read lately (scrubbing back): no decoding
        let behind = self.at.is_some_and(|a| ms + frame / 2 < a);
        if behind && let Some(i) = self.recent.iter().position(|(t, _)| *t <= ms && ms < t + frame.max(1)) {
            return Some(&self.recent[i].1);
        }
        let far = self.dec.as_ref().is_some_and(|d| ms > d.next_ms() + 2_000);
        if self.dec.is_none() || behind || far {
            // going back: from a second before, so the frames around land in `recent`
            let from = if behind { ms.saturating_sub(1_000) } else { ms };
            let from = from - from % self.step_ms;
            let sought = self.dec.as_mut().is_some_and(|d| d.seek(from));
            if !sought {
                self.dec = Decoder::open(&self.path, from, self.fps, self.size).ok();
            }
            self.at = None;
            self.recent.clear();
        }
        self.read_to(ms);
        // Past the last picture (a clip longer than its video, say a sound that runs on): the
        // last picture stays up. Read again from further back until it's reached.
        let mut back = 1_000;
        while self.recent.is_empty() && self.at.is_none() && ms > 0 {
            let from = ms.saturating_sub(back);
            let from = from - from % self.step_ms;
            let sought = self.dec.as_mut().is_some_and(|d| d.seek(from));
            if !sought {
                self.dec = Decoder::open(&self.path, from, self.fps, self.size).ok();
            }
            if self.dec.is_none() {
                break;
            }
            self.read_to(ms);
            if from == 0 {
                break;
            }
            back *= 4;
        }
        self.recent.back().map(|(_, f)| f)
    }

    /// Reads pictures until the one for `ms` is the latest (or the file ends).
    fn read_to(&mut self, ms: u64) {
        let Some(dec) = self.dec.as_mut() else { return };
        while self.at.is_none() || dec.next_ms() <= ms {
            let t = dec.next_ms();
            let Some(f) = dec.next_picture() else { break };
            let keep = if f.is_buffer() { RECENT_BUFFERS } else { self.keep };
            self.recent.push_back((t, f));
            while self.recent.len() > keep {
                self.recent.pop_front();
            }
            self.at = Some(t);
        }
    }
}

/// What a file holds: video (with or without sound), sound only, or a still; its size and length.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Contents {
    pub video: bool,
    pub audio: bool,
    pub still: bool,
    pub width: u32,
    pub height: u32,
    pub duration_ms: u64,
}

/// A file's audio tracks, by name (their title, else "Track 1", "Track 2"…; through the
/// [`backend`]).
pub fn audio_tracks(path: &Path) -> Vec<String> {
    backend().audio_tracks(path)
}

/// The track names muxers write when the track has none of its own.
pub(crate) const DEFAULT_TRACK_NAMES: [&str; 8] = [
    "SoundHandler",
    "VideoHandler",
    "Core Media Audio",
    "Core Media Video",
    "Apple Sound Media Handler",
    "Apple Video Media Handler",
    "ISO Media file produced by Google Inc.",
    "Mainconcept MP4 Sound Media Handler",
];

/// What a file holds (through the [`backend`]).
pub fn contents(path: &Path) -> Result<Contents, MediaError> {
    backend().contents(path)
}

/// One frame at `t_ms`, as RGBA at `size` (scrubbing; through the [`backend`]).
pub fn frame_at(path: &Path, t_ms: u64, size: (u32, u32)) -> Result<Vec<u8>, MediaError> {
    backend().frame_at(path, t_ms, size)
}

/// A video read frame by frame from `start_ms`, at `fps`, scaled to `size` (through the
/// [`backend`]).
pub struct Decoder {
    frames: Box<dyn VideoReader>,
    /// Frames read so far.
    pub read: u64,
}

impl Decoder {
    pub fn open(path: &Path, start_ms: u64, fps: f64, size: (u32, u32)) -> Result<Decoder, MediaError> {
        Ok(Decoder { frames: backend().video(path, start_ms, fps, size)?, read: 0 })
    }

    /// The source time of the next frame.
    pub fn next_ms(&self) -> u64 {
        self.frames.next_ms()
    }

    /// The next frame into `buf` (RGBA, `size`); false at the end.
    pub fn next(&mut self, buf: &mut Vec<u8>) -> bool {
        let ok = self.frames.next(buf);
        if ok {
            self.read += 1;
        }
        ok
    }

    /// Reads from `start_ms` from now on, when the reader can without opening the file again.
    pub fn seek(&mut self, start_ms: u64) -> bool {
        self.frames.seek(start_ms)
    }

    /// The next frame as the reader has it (see [`VideoReader::next_picture`]).
    pub fn next_picture(&mut self) -> Option<Picture> {
        let p = self.frames.next_picture();
        if p.is_some() {
            self.read += 1;
        }
        p
    }
}

/// Thumbnails (BGRA) and their size.
pub type Thumbnails = (Vec<Vec<u8>>, (u32, u32));

/// Thumbnails along a video of `duration_ms`, one every `every_ms`, `height` pixels tall and as
/// wide as the video's shape: BGRA, in order, and their size. Read from its keyframes (quick),
/// or every frame when it has too few keyframes for that (through the [`backend`]).
/// A filmstrip from sync samples only (each point shows the keyframe at or before it), so a
/// long recording whose keyframes are seconds apart (a browser's) gets its strip at once rather
/// than after every frame of it has been decoded. Points past the file's end show its last.
pub fn filmstrip_keyframes(
    path: &Path,
    duration_ms: u64,
    every_ms: u64,
    height: u32,
    aspect: f32,
) -> Result<Thumbnails, MediaError> {
    let size = ((((height as f32 * aspect).round() as u32).max(2)) & !1, height & !1);
    let every = every_ms.max(1);
    let times: Vec<u64> = (0..(duration_ms / every).max(1)).map(|k| k * every).collect();
    let frames = crate::native::NativeBackend.sync_frames(path, &times, size)?;
    if frames.is_empty() {
        return Err(MediaError::Unreadable(path.to_path_buf()));
    }
    // (as the backend's thumbnails: BGRA)
    let frames = frames
        .into_iter()
        .map(|mut f| {
            for p in f.as_chunks_mut::<4>().0 {
                p.swap(0, 2);
            }
            f
        })
        .collect();
    Ok((frames, size))
}

pub fn filmstrip(
    path: &Path,
    duration_ms: u64,
    every_ms: u64,
    height: u32,
    aspect: f32,
) -> Result<Thumbnails, MediaError> {
    let size = ((((height as f32 * aspect).round() as u32).max(2)) & !1, height & !1);
    let wanted = (duration_ms / every_ms.max(1)) as usize;
    let quick = backend().thumbnails(path, every_ms, size, true)?;
    if quick.len() * 2 >= wanted && !quick.is_empty() {
        return Ok((quick, size));
    }
    let all = backend().thumbnails(path, every_ms, size, false)?;
    if all.is_empty() {
        return Err(MediaError::Unreadable(path.to_path_buf()));
    }
    Ok((all, size))
}
