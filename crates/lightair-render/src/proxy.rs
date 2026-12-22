//! Proxies and reversed clips on Lightair's own reader and encoders. A file they can't read or
//! make gives an error with the reason.
//!
//! - **Proxies**: the media backend's pictures (a hardware decoder's, turned and scaled on the
//!   GPU at their precision; on Windows the decoder's Direct3D 11 textures, opened there) fitted
//!   in 1920×1080, encoded as HEVC (Main 10 when the source has more than 8 bits; H.264 on a
//!   Windows PC whose GPU has no HEVC encoder), a keyframe every half second, tagged; written to
//!   `.part.mp4` and put in place once whole.
//! - **Reversed clips**: the pictures read a GOP's worth at a time from the end, kept on the GPU,
//!   handed to the encoder last first; the sound read backwards in Rust
//!   ([`crate::sound::out::reversed`]).

use std::path::Path;

use crate::export_sink::{Sound, WavSound, Writer, rate_of};
use crate::exporter::{AudioCodec, Container, ExportSettings, PRESETS, Rate, VideoCodec};
use crate::media::{self, MediaError};

/// The largest a proxy is.
const PROXY_BOX: (u32, u32) = (1920, 1080);

/// Decoded frames a proxy keeps while the GPU converts them, so decoding runs ahead.
const HELD: usize = 3;

fn even(v: f64) -> u32 {
    ((v.round() as u32).max(2)) & !1
}

/// `size` fitted inside `max` (never larger), even.
fn fit(size: (u32, u32), max: (u32, u32)) -> (u32, u32) {
    let k = (max.0 as f64 / size.0.max(1) as f64).min(max.1 as f64 / size.1.max(1) as f64).min(1.0);
    (even(size.0 as f64 * k), even(size.1 as f64 * k))
}

/// Whether a file's video has more than 8 bits a sample.
fn deep(path: &Path) -> bool {
    lightair_media::probe(path)
        .is_ok_and(|info| info.tracks.iter().filter_map(|t| t.video.as_ref()).next().is_some_and(|v| v.bit_depth > 8))
}

/// A video track's frames, every one in order from a time, exact (the reader's own times, not
/// a rate's), each converted on the GPU for the encoder.
struct Frames {
    video: lightair_media::reader::Video,
    track: lightair_media::Track,
    started: bool,
    start_ns: i64,
}

impl Frames {
    fn open(path: &Path, start_ns: i64) -> Result<Frames, MediaError> {
        let err = |e: lightair_media::Error| MediaError::Failed(format!("{}: {e}", path.display()));
        let media = lightair_media::reader::open(path).map_err(err)?;
        let video = media.video(Default::default()).map_err(err)?;
        let track = video.track().clone();
        Ok(Frames { video, track, started: false, start_ns })
    }

    /// The next frame and its time from the file's start (ns).
    fn next(&mut self) -> Result<Option<(lightair_media::decode::VideoFrame, i64)>, MediaError> {
        let f = if self.started {
            self.video.next_frame()
        } else {
            self.started = true;
            self.video.frame_at_ns(self.start_ns)
        };
        let f = f.map_err(|e| MediaError::Failed(e.to_string()))?;
        Ok(f.map(|f| {
            let ns = self.video.timebase().to_ns(f.pts);
            (f, ns)
        }))
    }

    /// `frame` turned upright and scaled to `size` on the GPU, at its precision, into a texture of
    /// `format` (into `reuse` when it fits). The work is submitted, not done: on Windows the
    /// decoder reuses the frame's texture once it's dropped, so keep `frame` until the GPU has
    /// done it.
    fn texture(
        &self,
        frame: &lightair_media::decode::VideoFrame,
        gpu: &crate::compose::SharedGpu,
        size: (u32, u32),
        format: wgpu::TextureFormat,
        reuse: Option<&wgpu::Texture>,
    ) -> Option<wgpu::Texture> {
        use lightair_media::Colour;
        use lightair_media::decode::Pixels;
        let v = self.track.video.as_ref();
        let colour = if frame.image.colour == Colour::UNSPECIFIED {
            v.map_or(Colour::UNSPECIFIED, |v| v.colour)
        } else {
            frame.image.colour
        };
        let spec = crate::convert::Spec {
            colour: colour.or_default_for(frame.image.width, frame.image.height),
            siting: crate::convert::Siting::Left,
            turns: v.map_or(0, |v| (v.rotation.degrees() / 90) as u8),
            flip: v.is_some_and(|v| v.flip),
            out: Some(size),
            peak_nits: 1000.0,
        };
        match &frame.image.pixels {
            #[cfg(any(target_os = "macos", target_os = "ios"))]
            Pixels::PixelBuffer(b) => {
                // one reference given over to the buffer, released once it's been read
                let pb = unsafe { crate::texture::PixelBuffer::from_raw(b.clone().into_raw()) }?.with_spec(spec);
                pb.converted(&gpu.device, &gpu.queue, format, reuse)
            }
            Pixels::Cpu(image) => {
                let planes = crate::convert::upload(&gpu.device, &gpu.queue, image)?;
                crate::convert::convert(&gpu.device, &gpu.queue, &planes, &spec, format, reuse)
            }
            // Windows: the decoder's Direct3D 11 texture opened on the GPU and converted there,
            // as the Editor draws it (nothing read back)
            #[cfg(windows)]
            Pixels::D3d11(t) => {
                let planes = crate::texture_win::planes(&gpu.device, t)?;
                crate::convert::convert(&gpu.device, &gpu.queue, &planes, &spec, format, reuse)
            }
            #[allow(unreachable_patterns)]
            _ => None,
        }
    }
}

/// The writer for `settings` (HEVC); on Windows, H.264 when the GPU has no HEVC encoder (or
/// none for 10 bits). `sound` makes the sound each time it's asked; `quick`: a working copy
/// (made for speed, no sound).
fn open_writer(
    settings: &ExportSettings,
    size: (u32, u32),
    fps: (u32, u32),
    part: &Path,
    keyframe_s: f32,
    quick: bool,
    sound: &dyn Fn() -> Result<Option<Box<dyn Sound>>, MediaError>,
) -> Result<Writer, MediaError> {
    let failed = |e: String| MediaError::Failed(e);
    let open = |s: &ExportSettings| -> Result<Result<Writer, String>, MediaError> {
        Ok(if quick {
            Writer::open_quick(s, size, fps, part, keyframe_s)
        } else {
            Writer::open(s, size, fps, part, keyframe_s, sound()?, Vec::new())
        })
    };
    match open(settings)? {
        Ok(w) => Ok(w),
        Err(e) if cfg!(windows) && settings.video == VideoCodec::Hevc => {
            tracing::info!(error = %e, "no HEVC encoder here; H.264 makes it");
            let h264 = ExportSettings { video: VideoCodec::H264, ten_bit: false, ..*settings };
            open(&h264)?.map_err(failed)
        }
        Err(e) => Err(failed(e)),
    }
}

/// HEVC in MP4, no sound: what proxies and reversed clips are made as here.
fn hevc(ten_bit: bool, rate: Rate) -> ExportSettings {
    ExportSettings {
        container: Container::Mp4,
        video: VideoCodec::Hevc,
        ten_bit,
        rate,
        audio: None,
        size: None,
        fps: None,
        ..PRESETS[3].2
    }
}

/// A smaller copy of a video for editing (no sound): fitted in 1920×1080, a keyframe every half
/// second (quick to jump around in), written to `out` once it's whole. `progress(fraction)`
/// returns false to stop. Lightair's own reader and encoder make it.
pub fn make_proxy(
    file: &Path,
    out: &Path,
    duration_ms: u64,
    mut progress: impl FnMut(f32) -> bool,
) -> Result<(), MediaError> {
    native_proxy(file, out, duration_ms, None, &mut progress).map_err(|(_, e)| e)
}

/// A proxy of the size and format asked for (Media › Proxies…), made as [`make_proxy`] does.
pub fn make_proxy_as(
    file: &Path,
    out: &Path,
    duration_ms: u64,
    choice: crate::media_facts::ProxyChoice,
    mut progress: impl FnMut(f32) -> bool,
) -> Result<(), MediaError> {
    native_proxy(file, out, duration_ms, Some(choice), &mut progress).map_err(|(_, e)| e)
}

/// The native proxy; the error says whether anything had been encoded.
fn native_proxy(
    file: &Path,
    out: &Path,
    duration_ms: u64,
    choice: Option<crate::media_facts::ProxyChoice>,
    progress: &mut dyn FnMut(f32) -> bool,
) -> Result<(), (bool, MediaError)> {
    let early = |e: MediaError| (false, e);
    let t0 = std::time::Instant::now();
    let probe = media::probe(file).map_err(early)?;
    let size = match choice {
        Some(c) => c.size.of((probe.width, probe.height)),
        None => fit((probe.width, probe.height), PROXY_BOX),
    };
    let fps = rate_of(if probe.fps > 0.0 { probe.fps } else { 30.0 });
    let fps_f = fps.0 as f64 / fps.1 as f64;
    let ten = deep(file);
    // enough for a picture to edit by: about 4 Mb/s at 1080p30
    let kbps = ((size.0 as f64 * size.1 as f64 * fps_f / 15_000.0) as u32).clamp(1_500, 16_000);
    let mut settings = hevc(ten, Rate::Bitrate(kbps));
    match choice.map(|c| c.format) {
        Some(crate::media_facts::ProxyFormat::H264) => {
            settings = ExportSettings { video: VideoCodec::H264, ten_bit: false, ..settings };
        }
        Some(crate::media_facts::ProxyFormat::ProRes) => {
            settings = ExportSettings {
                container: Container::Mov,
                video: VideoCodec::ProRes,
                profile: 0,
                ten_bit: true,
                rate: Rate::Quality(100),
                ..settings
            };
        }
        _ => {}
    }
    if let Some(d) = out.parent() {
        std::fs::create_dir_all(d).map_err(|e| early(e.into()))?;
    }
    let part = out.with_extension(format!("part.{}", out.extension().and_then(|e| e.to_str()).unwrap_or("mp4")));
    let probed = t0.elapsed().as_secs_f64();
    let t0 = std::time::Instant::now();
    let gpu = crate::compose::shared_gpu().map_err(|e| early(MediaError::Failed(e)))?;
    let gpu_s = t0.elapsed().as_secs_f64();
    let t0 = std::time::Instant::now();
    let mut writer = open_writer(&settings, size, fps, &part, 0.5, true, &|| Ok(None)).map_err(early)?;
    let writer_s = t0.elapsed().as_secs_f64();
    let t0 = std::time::Instant::now();
    let mut frames = Frames::open(file, 0).map_err(early)?;
    let reader_s = t0.elapsed().as_secs_f64();
    let total_ns = (duration_ms.max(1) * 1_000_000) as f32;
    let mut reuse: Option<wgpu::Texture> = None;
    let mut held = std::collections::VecDeque::new();
    let mut i = 0u64;
    let mut first_ns = None;
    let started = std::time::Instant::now();
    let (mut read, mut scale) = (0.0, 0.0);
    let result = (|| {
        loop {
            let t0 = std::time::Instant::now();
            let Some((f, ns)) = frames.next().map_err(|e| (i > 0, e))? else { break };
            read += t0.elapsed().as_secs_f64();
            let t0 = std::time::Instant::now();
            let t = frames
                .texture(&f, &gpu, size, wgpu::TextureFormat::Rgba16Float, reuse.as_ref())
                .ok_or_else(|| (i > 0, MediaError::Failed("a picture couldn't be converted".into())))?;
            scale += t0.elapsed().as_secs_f64();
            // each picture at its own time (a variable rate stays as it was)
            let at = ns - *first_ns.get_or_insert(ns);
            writer.picture_at(&t, at, false).map_err(|e| (i > 0, MediaError::Failed(e)))?;
            reuse = Some(t);
            // the frame kept until the GPU has done the work submitted with it, the next ones
            // decoded meanwhile
            held.push_back((f, gpu.queue.submit(std::iter::empty())));
            if held.len() > HELD {
                let t0 = std::time::Instant::now();
                let (f, done) = held.pop_front().expect("there's one");
                let _ = gpu.device.poll(wgpu::PollType::Wait { submission_index: Some(done), timeout: None });
                drop(f);
                scale += t0.elapsed().as_secs_f64();
            }
            i += 1;
            if !progress((ns as f32 / total_ns).min(1.0)) {
                return Err((true, MediaError::Failed("stopped".into())));
            }
        }
        if i == 0 {
            return Err((false, MediaError::Unreadable(file.to_path_buf())));
        }
        let _ = gpu.device.poll(wgpu::PollType::wait_indefinitely());
        held.clear();
        let times = writer.finish_timed().map_err(|e| (true, MediaError::Failed(e)))?;
        let total = started.elapsed().as_secs_f64();
        tracing::debug!(?times, probed, gpu_s, writer_s, reader_s, read, scale, total, "proxy times");
        if std::env::var_os("LIGHTAIR_EXPORT_PROFILE").is_some() {
            eprintln!(
                "proxy {total:.3} s, {i} pictures ({:.0}/s), before them: probe {probed:.3}, GPU {gpu_s:.3}, \
                 encoder {writer_s:.3}, reader {reader_s:.3}; read {read:.3}, scale {scale:.3}, {times:?}",
                i as f64 / total.max(1e-9)
            );
        }
        std::fs::rename(&part, out).map_err(|e| (true, e.into()))
    })();
    if result.is_err() {
        let _ = gpu.device.poll(wgpu::PollType::wait_indefinitely());
        let _ = std::fs::remove_file(&part);
    }
    result
}

/// How long a stretch of pictures is read at once when reversing (about a GOP).
const REVERSE_STEP_MS: u64 = 500;

/// `from_ms..to_ms` of a file played backwards into `out` (an MP4: HEVC, Main 10 for deeper
/// sources, and AAC; or a WAV for a sound file): its pictures in reverse order, its sound
/// (audio track `track`) read backwards, by Lightair's own reader and encoders.
pub fn reverse(
    file: &Path,
    track: Option<u32>,
    sound: bool,
    (from_ms, to_ms): (u64, u64),
    out: &Path,
) -> Result<(), MediaError> {
    if out.extension().is_some_and(|e| e.eq_ignore_ascii_case("wav")) {
        return crate::sound::out::reversed(file, track, (from_ms, to_ms), out);
    }
    native_reverse(file, track, sound, (from_ms, to_ms), out).map_err(|(_, e)| e)
}

fn native_reverse(
    file: &Path,
    track: Option<u32>,
    sound: bool,
    (from_ms, to_ms): (u64, u64),
    out: &Path,
) -> Result<(), (bool, MediaError)> {
    let early = |e: MediaError| (false, e);
    let probe = media::probe(file).map_err(early)?;
    let size = (probe.width.max(2) & !1, probe.height.max(2) & !1);
    let fps = rate_of(if probe.fps > 0.0 { probe.fps } else { 30.0 });
    let fps_f = fps.0 as f64 / fps.1 as f64;
    let ten = deep(file);
    let to_ms = to_ms.min(probe.duration_ms.max(1));
    let from_ms = from_ms.min(to_ms);
    // the sound, read backwards into a WAV first
    let wav = crate::sound::cache().join(format!("reversed-{}.wav", lightair_model::Id::new()));
    let gone = Gone(wav.clone());
    if sound {
        crate::sound::out::reversed(file, track, (from_ms, to_ms), &wav).map_err(early)?;
    }
    let sounds = || -> Result<Option<Box<dyn Sound>>, MediaError> {
        Ok(if sound { Some(Box::new(WavSound::open(&wav)?)) } else { None })
    };
    let settings =
        ExportSettings { audio: sound.then_some(AudioCodec::Aac), audio_kbps: 256, ..hevc(ten, Rate::Quality(85)) };
    let gpu = crate::compose::shared_gpu().map_err(|e| early(MediaError::Failed(e)))?;
    let part = out.with_extension("part.mp4");
    let mut writer = open_writer(&settings, size, fps, &part, 2.0, false, &sounds).map_err(early)?;
    // pictures kept between reads: 16-bit float for deep sources, else 8-bit
    let keep = if ten { wgpu::TextureFormat::Rgba16Float } else { wgpu::TextureFormat::Rgba8Unorm };
    let step = 1000.0 / fps_f;
    let frames = ((to_ms - from_ms) as f64 / step).round().max(1.0) as u64;
    let mut written = 0u64;

    let result = (|| {
        // stretches from the end: the frames n in [a, b) shown at from_ms + n × step
        let per = ((REVERSE_STEP_MS as f64 / step).round() as u64).max(1);
        let mut b = frames;
        while b > 0 {
            let a = b.saturating_sub(per);
            // the stretch's frames, read from its start (the reader keeps the file and its
            // decoded pictures)
            let start_ns = from_ms as i64 * 1_000_000 + (a as f64 * step * 1e6).round() as i64;
            let end_ns = from_ms as i64 * 1_000_000 + (b as f64 * step * 1e6).round() as i64;
            let half = (step * 5e5) as i64;
            let mut frames = Frames::open(file, start_ns).map_err(|e| (written > 0, e))?;
            let mut held = Vec::with_capacity((b - a) as usize);
            while let Some((f, ns)) = frames.next().map_err(|e| (written > 0, e))? {
                if held.is_empty() && ns > start_ns + half {
                    return Err((written > 0, MediaError::Failed("the reader skipped ahead".into())));
                }
                if ns >= end_ns - half || held.len() as u64 >= b - a {
                    break;
                }
                let t = frames
                    .texture(&f, &gpu, size, keep, None)
                    .ok_or_else(|| (written > 0, MediaError::Failed("a picture couldn't be converted".into())))?;
                // the frame goes next: the GPU has to have read it
                let _ = gpu.device.poll(wgpu::PollType::wait_indefinitely());
                drop(f);
                held.push(t);
            }
            for t in held.iter().rev() {
                writer.picture(t, written, false).map_err(|e| (written > 0, MediaError::Failed(e)))?;
                written += 1;
                let ms = (written as f64 * step) as u64;
                writer.ahead(ms).map_err(|e| (true, MediaError::Failed(e)))?;
            }
            b = a;
        }
        if written == 0 {
            return Err((false, MediaError::Unreadable(file.to_path_buf())));
        }
        writer.finish().map_err(|e| (true, MediaError::Failed(e)))?;
        std::fs::rename(&part, out).map_err(|e| (true, e.into()))
    })();
    drop(gone);
    if result.is_err() {
        let _ = std::fs::remove_file(&part);
    }
    result
}

/// A file removed when this goes.
struct Gone(std::path::PathBuf);

impl Drop for Gone {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}
