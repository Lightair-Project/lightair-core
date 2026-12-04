//! Media read by Lightair's own stack ([`lightair_media`]): [`NativeBackend`] is a
//! [`Backend`] over its reader, and [`Chain`] puts it first with FFmpeg's ([`Ffmpeg`]) behind it
//! for whatever it can't read yet (a format, a codec, a failure): the app sets
//! `set_backend(Arc::new(Chain::default()))`.
//!
//! - Video comes at the asked rate ([`reader::Paced`], like FFmpeg's `fps` filter) and size,
//!   exact frames from a seek. On macOS and iOS a hardware decoder's picture is handed on as it
//!   is (`Picture::Buffer`, converted and scaled on the GPU when drawn: [`crate::convert`]);
//!   a software decoder's is uploaded and converted on the GPU (`Picture::Texture`).
//! - One frame (`frame_at`), filmstrips (sync samples only) and the check tool's thumbnails are
//!   converted on the GPU and read back.
//! - Sound at any rate and channel count, ranges decoded from a seek.

use std::path::Path;
use std::sync::Arc;

use lightair_media::decode::{Pixels, VideoFrame, VideoOptions};
use lightair_media::reader::{self, Media, Paced};
use lightair_media::{Colour, Track};

use crate::convert::{self, Siting, Spec};
use crate::media::{Backend, Contents, Ffmpeg, MediaError, Picture, Probe, VideoReader};

fn err(path: &Path, e: lightair_media::Error) -> MediaError {
    match e {
        lightair_media::Error::Io(e) => MediaError::Io(e),
        e => MediaError::Failed(format!("{}: {e}", path.display())),
    }
}

/// Lightair's own media reading.
#[derive(Debug, Default, Clone, Copy)]
pub struct NativeBackend;

fn open(path: &Path) -> Result<Arc<Media>, MediaError> {
    reader::open(path).map_err(|e| err(path, e))
}

/// How a track's frame is converted to be shown at `size`.
fn spec_of(frame: &VideoFrame, track: &Track, size: (u32, u32)) -> Spec {
    let v = track.video.as_ref();
    let colour = if frame.image.colour == Colour::UNSPECIFIED {
        v.map_or(Colour::UNSPECIFIED, |v| v.colour)
    } else {
        frame.image.colour
    };
    Spec {
        colour: colour.or_default_for(frame.image.width, frame.image.height),
        siting: Siting::Left,
        turns: v.map_or(0, |v| (v.rotation.degrees() / 90) as u8),
        flip: v.is_some_and(|v| v.flip),
        out: Some(size),
        peak_nits: 1000.0,
    }
}

/// A decoded frame as the compositor draws it, at `size`.
fn picture_of(frame: &VideoFrame, track: &Track, size: (u32, u32)) -> Option<Picture> {
    let spec = spec_of(frame, track, size);
    #[allow(unreachable_patterns)] // only CPU pictures where there's no platform decoder
    match &frame.image.pixels {
        #[cfg(any(target_os = "macos", target_os = "ios"))]
        Pixels::PixelBuffer(b) => {
            // one reference given over to the renderer's buffer
            let raw = b.clone().into_raw();
            let pb = unsafe { crate::texture::PixelBuffer::from_raw(raw) }?;
            Some(Picture::Buffer(pb.with_spec(spec)))
        }
        Pixels::Cpu(image) => {
            let gpu = crate::compose::shared_gpu().ok()?;
            let planes = convert::upload(&gpu.device, &gpu.queue, image)?;
            convert::convert(&gpu.device, &gpu.queue, &planes, &spec, wgpu::TextureFormat::Rgba16Float, None)
                .map(Picture::Texture)
        }
        #[cfg(windows)]
        Pixels::D3d11(t) => {
            let gpu = crate::compose::shared_gpu().ok()?;
            let planes = crate::texture_win::planes(&gpu.device, t)?;
            let converted =
                convert::convert(&gpu.device, &gpu.queue, &planes, &spec, wgpu::TextureFormat::Rgba16Float, None);
            // the decoder reuses the frame's texture once the frame is dropped: wait until the
            // GPU is done reading it
            let _ = gpu.device.poll(wgpu::PollType::wait_indefinitely());
            converted.map(Picture::Texture)
        }
        #[allow(unreachable_patterns)]
        _ => None,
    }
}

/// A decoded frame as RGBA bytes at `size` (converted on the GPU, dithered to 8 bits).
fn rgba_of(frame: &VideoFrame, track: &Track, size: (u32, u32)) -> Option<Vec<u8>> {
    let spec = spec_of(frame, track, size);
    match &frame.image.pixels {
        Pixels::Cpu(image) => {
            let gpu = crate::compose::shared_gpu().ok()?;
            let planes = convert::upload(&gpu.device, &gpu.queue, image)?;
            let t = convert::convert(&gpu.device, &gpu.queue, &planes, &spec, wgpu::TextureFormat::Rgba8Unorm, None)?;
            crate::compose::read_texture(&t)
        }
        _ => picture_of(frame, track, size)?.rgba().into_owned().into(),
    }
}

/// A still picture as straight RGBA at `size` (the decoder gives it premultiplied). Without
/// lightair-media's stills (an app built without `native`), pictures aren't read here.
#[cfg(not(feature = "stills"))]
fn still_rgba(path: &Path, _size: (u32, u32)) -> Result<Vec<u8>, MediaError> {
    Err(MediaError::Unreadable(path.to_path_buf()))
}

/// A still picture as straight RGBA at `size` (the decoder gives it premultiplied).
#[cfg(feature = "stills")]
fn still_rgba(path: &Path, size: (u32, u32)) -> Result<Vec<u8>, MediaError> {
    let still = lightair_media::still::read_still(path).map_err(|e| err(path, e))?;
    let mut image = still.image.clone();
    let mut px = image.planes[0].data.to_vec();
    for p in px.as_chunks_mut::<4>().0 {
        let a = p[3] as u32;
        if a > 0 && a < 255 {
            for c in &mut p[..3] {
                *c = ((*c as u32 * 255 + a / 2) / a).min(255) as u8;
            }
        }
    }
    if (still.width, still.height) == size {
        return Ok(px);
    }
    image.planes[0].data = px.into();
    let gpu = crate::compose::shared_gpu().map_err(MediaError::Failed)?;
    let planes =
        convert::upload(&gpu.device, &gpu.queue, &image).ok_or_else(|| MediaError::Unreadable(path.to_path_buf()))?;
    let spec =
        Spec { out: Some(size), ..Spec::new(Colour { primaries: 1, transfer: 13, matrix: 0, full_range: true }, size) };
    let t = convert::convert(&gpu.device, &gpu.queue, &planes, &spec, wgpu::TextureFormat::Rgba8Unorm, None)
        .ok_or_else(|| MediaError::Unreadable(path.to_path_buf()))?;
    crate::compose::read_texture(&t).ok_or_else(|| MediaError::Unreadable(path.to_path_buf()))
}

/// The names muxers give tracks that have none of their own.
fn named(t: &Track) -> Option<String> {
    t.title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty() && !crate::media::DEFAULT_TRACK_NAMES.contains(s))
        .map(String::from)
}

impl Backend for NativeBackend {
    fn contents(&self, path: &Path) -> Result<Contents, MediaError> {
        let m = open(path)?;
        let info = m.info();
        if let Some((width, height)) = info.still {
            return Ok(Contents { video: true, audio: false, still: true, width, height, duration_ms: 0 });
        }
        let video = m.video_track();
        let audio = m.audio_tracks().next().is_some();
        if video.is_none() && !audio {
            return Err(MediaError::Unreadable(path.to_path_buf()));
        }
        let (width, height) = video.and_then(|t| t.video.as_ref()).map_or((0, 0), |v| v.shown_size());
        Ok(Contents {
            video: video.is_some(),
            audio,
            still: false,
            width,
            height,
            duration_ms: (info.duration_ns.max(0) / 1_000_000) as u64,
        })
    }

    fn probe(&self, path: &Path) -> Result<Probe, MediaError> {
        let m = open(path)?;
        let t = m.video_track().ok_or_else(|| MediaError::Unreadable(path.to_path_buf()))?;
        let v = t.video.as_ref().ok_or_else(|| MediaError::Unreadable(path.to_path_buf()))?;
        let (width, height) = v.shown_size();
        let fps = v.frame_rate.map(|r| r.as_f64()).filter(|f| *f > 0.0).unwrap_or(30.0);
        Ok(Probe { width, height, fps, duration_ms: (m.info().duration_ns.max(0) / 1_000_000) as u64 })
    }

    fn audio_tracks(&self, path: &Path) -> Vec<String> {
        let Ok(m) = open(path) else { return Vec::new() };
        m.audio_tracks().enumerate().map(|(n, t)| named(t).unwrap_or_else(|| format!("Track {}", n + 1))).collect()
    }

    fn video(
        &self,
        path: &Path,
        start_ms: u64,
        fps: f64,
        size: (u32, u32),
    ) -> Result<Box<dyn VideoReader>, MediaError> {
        Ok(Box::new(NativeVideo::open(path, start_ms, fps, size)?))
    }

    fn frame_at(&self, path: &Path, t_ms: u64, size: (u32, u32)) -> Result<Vec<u8>, MediaError> {
        let m = open(path)?;
        if m.info().still.is_some() {
            return still_rgba(path, size);
        }
        let mut v = m.video(VideoOptions::default()).map_err(|e| err(path, e))?;
        // the frame shown during millisecond `t_ms`: the Editor times frames in whole ms, cut short
        // (a frame at 33.3 ms is asked for at 33), so a frame starting within it counts
        let ts = (lightair_media::Timebase::MILLIS.rescale_floor(t_ms as i64 + 1, v.timebase()) - 1).max(0);
        let f = v.frame_at(ts).map_err(|e| err(path, e))?.ok_or_else(|| MediaError::Unreadable(path.to_path_buf()))?;
        rgba_of(&f, v.track(), size).ok_or_else(|| MediaError::Failed("the frame couldn't be converted".into()))
    }

    fn audio(&self, path: &Path, track: Option<u32>, rate: u32, channels: u32) -> Result<Vec<f32>, MediaError> {
        let m = open(path)?;
        let t = m.audio_track(track).ok_or_else(|| MediaError::Unreadable(path.to_path_buf()))?.index;
        m.audio(t, rate, channels as u16).map_err(|e| err(path, e))
    }

    fn audio_range(
        &self,
        path: &Path,
        track: Option<u32>,
        rate: u32,
        channels: u32,
        from: u64,
        frames: usize,
    ) -> Result<Vec<f32>, MediaError> {
        let m = open(path)?;
        let t = m.audio_track(track).ok_or_else(|| MediaError::Unreadable(path.to_path_buf()))?.index;
        m.audio_range(t, rate, channels as u16, from, frames).map_err(|e| err(path, e))
    }

    fn thumbnails(
        &self,
        path: &Path,
        every_ms: u64,
        size: (u32, u32),
        keyframes: bool,
    ) -> Result<Vec<Vec<u8>>, MediaError> {
        let m = open(path)?;
        let t = m.video_track().ok_or_else(|| MediaError::Unreadable(path.to_path_buf()))?.clone();
        let every = every_ms.max(1);
        let wanted = ((m.info().duration_ns.max(0) / 1_000_000) as u64 / every).max(1);
        let bgra = |rgba: Vec<u8>| {
            let mut b = rgba;
            for p in b.as_chunks_mut::<4>().0 {
                p.swap(0, 2);
            }
            b
        };
        if keyframes {
            let times: Vec<i64> = (0..wanted)
                .map(|k| lightair_media::Timebase::MILLIS.rescale_floor((k * every) as i64, t.timebase))
                .collect();
            let frames = m.keyframes(t.index, &times, VideoOptions::default()).map_err(|e| err(path, e))?;
            let mut distinct: Vec<i64> = frames.iter().map(|f| f.pts).collect();
            distinct.dedup();
            let mut out = Vec::with_capacity(frames.len());
            let mut last: Option<(i64, Vec<u8>)> = None;
            for f in &frames {
                // too few sync samples: only those (the caller reads every frame instead)
                if distinct.len() * 2 < wanted as usize && last.as_ref().is_some_and(|(p, _)| *p == f.pts) {
                    continue;
                }
                let px = match &last {
                    Some((p, px)) if *p == f.pts => px.clone(),
                    _ => bgra(
                        rgba_of(f, &t, size)
                            .ok_or_else(|| MediaError::Failed("a thumbnail couldn't be made".into()))?,
                    ),
                };
                last = Some((f.pts, px.clone()));
                out.push(px);
            }
            return Ok(out);
        }
        let v = m.video(VideoOptions::default()).map_err(|e| err(path, e))?;
        let mut paced = Paced::new(v, 0, lightair_media::Rational::new(1000, every as u32));
        let mut out = Vec::new();
        while out.len() < wanted as usize + 1 {
            match paced.next_frame() {
                Ok(Some(f)) => out.push(bgra(
                    rgba_of(&f, &t, size).ok_or_else(|| MediaError::Failed("a thumbnail couldn't be made".into()))?,
                )),
                Ok(None) => break,
                Err(e) => return Err(err(path, e)),
            }
        }
        Ok(out)
    }
}

/// A video read at an asked rate and size by Lightair's reader.
struct NativeVideo {
    paced: Paced,
    track: Track,
    size: (u32, u32),
    /// The first frame, read when opened (so a file that can't be decoded fails there).
    first: Option<Option<Picture>>,
    next_ms: u64,
}

impl NativeVideo {
    fn open(path: &Path, start_ms: u64, fps: f64, size: (u32, u32)) -> Result<NativeVideo, MediaError> {
        let m = open(path)?;
        let v = m.video(VideoOptions::default()).map_err(|e| err(path, e))?;
        let track = v.track().clone();
        let mut paced = Paced::new(v, start_ms as i64 * 1_000_000, reader::rate_of(fps));
        let next_ms = start_ms;
        let first = paced.next_frame().map_err(|e| err(path, e))?;
        let first = match first {
            Some(f) => Some(Some(
                picture_of(&f, &track, size).ok_or_else(|| MediaError::Failed("the frame couldn't be shown".into()))?,
            )),
            None => Some(None),
        };
        Ok(NativeVideo { paced, track, size, first, next_ms })
    }
}

impl VideoReader for NativeVideo {
    fn next_ms(&self) -> u64 {
        self.next_ms
    }

    fn next(&mut self, buf: &mut Vec<u8>) -> bool {
        let Some(p) = self.next_picture() else { return false };
        buf.clear();
        buf.extend_from_slice(&p.rgba());
        true
    }

    fn seek(&mut self, start_ms: u64) -> bool {
        self.paced.restart(start_ms as i64 * 1_000_000);
        self.first = None;
        self.next_ms = start_ms;
        true
    }

    fn next_picture(&mut self) -> Option<Picture> {
        let p = match self.first.take() {
            Some(p) => p,
            None => match self.paced.next_frame() {
                Ok(Some(f)) => picture_of(&f, &self.track, self.size),
                Ok(None) => None,
                Err(e) => {
                    tracing::warn!("reading stopped: {e}");
                    None
                }
            },
        };
        if p.is_some() {
            self.next_ms = (self.paced.next_ns().max(0) / 1_000_000) as u64;
        }
        p
    }
}

/// Lightair's own reading first, FFmpeg's for what it can't do yet (until FFmpeg's removal,
/// phase 6 of the plan). Each fallback is logged.
#[derive(Default)]
pub struct Chain {
    pub native: NativeBackend,
    pub fallback: Ffmpeg,
}

impl Chain {
    fn either<T>(
        &self,
        what: &str,
        path: &Path,
        native: impl FnOnce() -> Result<T, MediaError>,
        fallback: impl FnOnce() -> Result<T, MediaError>,
    ) -> Result<T, MediaError> {
        match native() {
            Ok(v) => Ok(v),
            Err(e) => {
                tracing::info!("{what}: FFmpeg reads {} ({e})", path.display());
                fallback()
            }
        }
    }
}

impl Backend for Chain {
    fn contents(&self, path: &Path) -> Result<Contents, MediaError> {
        self.either("contents", path, || self.native.contents(path), || self.fallback.contents(path))
    }

    fn probe(&self, path: &Path) -> Result<Probe, MediaError> {
        self.either("probe", path, || self.native.probe(path), || self.fallback.probe(path))
    }

    fn audio_tracks(&self, path: &Path) -> Vec<String> {
        match open(path) {
            Ok(_) => self.native.audio_tracks(path),
            Err(_) => self.fallback.audio_tracks(path),
        }
    }

    fn video(
        &self,
        path: &Path,
        start_ms: u64,
        fps: f64,
        size: (u32, u32),
    ) -> Result<Box<dyn VideoReader>, MediaError> {
        self.either(
            "video",
            path,
            || self.native.video(path, start_ms, fps, size),
            || self.fallback.video(path, start_ms, fps, size),
        )
    }

    fn frame_at(&self, path: &Path, t_ms: u64, size: (u32, u32)) -> Result<Vec<u8>, MediaError> {
        self.either(
            "frame",
            path,
            || self.native.frame_at(path, t_ms, size),
            || self.fallback.frame_at(path, t_ms, size),
        )
    }

    fn audio(&self, path: &Path, track: Option<u32>, rate: u32, channels: u32) -> Result<Vec<f32>, MediaError> {
        self.either(
            "audio",
            path,
            || self.native.audio(path, track, rate, channels),
            || self.fallback.audio(path, track, rate, channels),
        )
    }

    fn audio_range(
        &self,
        path: &Path,
        track: Option<u32>,
        rate: u32,
        channels: u32,
        from: u64,
        frames: usize,
    ) -> Result<Vec<f32>, MediaError> {
        self.either(
            "audio",
            path,
            || self.native.audio_range(path, track, rate, channels, from, frames),
            || self.fallback.audio_range(path, track, rate, channels, from, frames),
        )
    }

    fn thumbnails(
        &self,
        path: &Path,
        every_ms: u64,
        size: (u32, u32),
        keyframes: bool,
    ) -> Result<Vec<Vec<u8>>, MediaError> {
        self.either(
            "thumbnails",
            path,
            || self.native.thumbnails(path, every_ms, size, keyframes),
            || self.fallback.thumbnails(path, every_ms, size, keyframes),
        )
    }
}
