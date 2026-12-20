//! The export (docs/plans/video-editor.md, Export): the sequence renderer
//! draws each frame on the GPU into a 16-bit float texture, the export's last pass
//! ([`crate::to_yuv`]) converts it straight into what the encoder takes, and the sink encodes and
//! writes with `lightair-encode`; the sound comes from the Rust mix ([`SoundOut`]: resampled,
//! downmixed and brought to its loudness), a second ahead of the pictures.
//!
//! - **VideoToolbox** (macOS: H.264, HEVC 8- and 10-bit, HEVC with alpha, every ProRes): the
//!   frame is converted into the encoder's own IOSurface pixel buffers (NV12, P010, 10-bit 4:2:2,
//!   16-bit A·Y'CbCr 4:4:4, BGRA), nothing read back to the CPU.
//! - **The GPU's encoder on Windows** (H.264, HEVC Main and Main 10, AV1 where the GPU has it:
//!   NVENC, AMF or oneVPL, else Media Foundation; `export_win.rs`): the frame is converted into
//!   the encoder's own shared Direct3D 11 textures (NV12, P010) from the renderer's Direct3D 12
//!   device, a shared fence ordering the two, nothing read back. ProRes has no encoder there.
//! - **Software encoders** (VP9 with and without alpha, AV1 where the GPU has no AV1 encoder,
//!   FFV1, GIF, PNG): converted on the GPU, read back once.
//! - **Sound**: AAC, Apple Lossless and Opus through the platform, FLAC and PCM here; WAV and
//!   FLAC files written directly.
//! - Every picture is tagged with its colour (BT.709, limited range, the sequence's space);
//!   10-bit formats get 10 bits from the renderer's float output; 8-bit ones are dithered.
//!   Keyframes are put at the sequence's cuts. Subtitles go in as `tx3g`, `S_TEXT` or WebVTT.
//!
//! What it can't make here (a codec this build or this computer lacks: no hardware HEVC encoder,
//! ProRes on Windows) it says before the first frame, with the reason ([`Failure::started`]
//! false: nothing was written).

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use lightair_encode::encoder::{EncodedVideo, Hardware, InputFormat, VideoOutput, VideoSettings};
use lightair_encode::{
    AlphaMode, AudioFormat, Color, Container as Box_, Packet, Pcm, Recorder, RecorderOptions, SubtitleFormat,
    TrackFormat, TrackSpec, VideoCodec as VCodec, VideoFormat,
};

pub use wgpu;

use crate::exporter::{AudioCodec, Container, ExportSettings, Rate, VideoCodec};
use crate::media::MediaError;
use crate::seqrender::SequenceRenderer;
use crate::sound::out::{Format, SoundOut, Target};
use crate::to_yuv::{Coding, Converter, Pass, Place, Readback};

#[cfg(windows)]
#[path = "export_win.rs"]
mod win;

/// Why an export stopped, and whether it had started writing (false: it stopped before the first
/// frame, and nothing was written).
#[derive(Debug)]
pub struct Failure {
    pub started: bool,
    pub error: MediaError,
}

fn before(e: impl std::fmt::Display) -> Failure {
    Failure { started: false, error: MediaError::Failed(e.to_string()) }
}

fn after(e: impl std::fmt::Display) -> Failure {
    Failure { started: true, error: MediaError::Failed(e.to_string()) }
}

/// The export's frame rate as a fraction (NTSC rates exact).
pub fn rate_of(fps: f64) -> (u32, u32) {
    for (n, d) in [(24_000, 1001), (30_000, 1001), (60_000, 1001), (120_000, 1001)] {
        if (fps - n as f64 / d as f64).abs() < 0.005 {
            return (n, d);
        }
    }
    if (fps - fps.round()).abs() < 0.001 {
        return (fps.round().max(1.0) as u32, 1);
    }
    ((fps * 1000.0).round().max(1.0) as u32, 1000)
}

/// The quality 0..100 of an export as the GPU's encoder's 0..1 on Windows: a constant-quality
/// level of 36 − 0.2q for H.264 and 38 − 0.2q for HEVC (of 51), 50 − 0.3q for AV1 (of 63), so a
/// project's quality makes the same files as before; the encoders' level is (1 − quality) × 51
/// (63 for NVENC's AV1).
#[cfg(windows)]
fn gpu_quality_of(codec: VCodec, rate: Rate) -> Option<f32> {
    let Rate::Quality(q) = rate else { return None };
    let q = q.min(100) as f32;
    let k = match codec {
        VCodec::Av1 => 1.0 - (50.0 - 0.3 * q) / 63.0,
        VCodec::Hevc { .. } => 1.0 - (38.0 - 0.2 * q) / 51.0,
        _ => 1.0 - (36.0 - 0.2 * q) / 51.0,
    };
    Some(k.clamp(0.0, 1.0))
}

/// The quality 0..100 of an export as the encoder's 0..1, on one scale for every encoder (so a
/// project's quality makes the same files as before): VideoToolbox's quality 30 + 0.65q (of
/// 100); VP9's CRF 48 − 0.3q (libvpx's cq level is (1 − quality) × 63); AV1's CRF 50 − 0.3q
/// (SVT-AV1's is 10 + (1 − quality) × 45).
fn quality_of(codec: VCodec, rate: Rate) -> Option<f32> {
    let Rate::Quality(q) = rate else { return None };
    let q = q.min(100) as f32;
    let k = match codec {
        VCodec::Vp9 => 1.0 - (48.0 - 0.3 * q) / 63.0,
        VCodec::Av1 => 1.0 - (50.0 - 0.3 * q - 10.0) / 45.0,
        _ => (30.0 + 0.65 * q) / 100.0,
    };
    Some(k.clamp(0.0, 1.0))
}

/// Where frame `i` falls at `step` ms a frame, in whole ms: the first millisecond inside it (a
/// frame starting at 33.33 ms is shown from 34), so a source at the same rate gives frame `i`.
pub fn at_ms(i: u64, step: f64) -> u64 {
    (i as f64 * step - 1e-6).ceil().max(0.0) as u64
}

/// The colour every export is tagged with: the canvas's, sRGB-encoded with BT.709 primaries and
/// matrix (limited range), so players show it as the canvas draws it.
pub const EXPORT_COLOR: Color = Color::SRGB;

/// Where an export's time went, in seconds: logged when it ends (`LIGHTAIR_EXPORT_PROFILE=1`
/// prints it too), what to look at when an export is slow.
#[derive(Debug, Default, Clone, Copy)]
pub struct Times {
    /// The sound measured for its loudness before the first picture.
    pub sound_first: f64,
    /// The encoders and the file opened.
    pub open: f64,
    /// The renderer drawing the frames (decoding the sources included).
    pub draw: f64,
    /// Frames converted for the encoder and handed to the GPU.
    pub convert: f64,
    /// Waiting for the GPU to finish a converted frame.
    pub gpu_wait: f64,
    /// Inside the encoder's calls (a hardware encoder blocks there when it's busy).
    pub encode: f64,
    /// The export waiting for the encoder to take more pictures.
    pub behind: f64,
    /// The sound mixed and encoded alongside the pictures.
    pub sound: f64,
    /// The encoders emptied at the end.
    pub flush: f64,
    /// The file's index written and the file finished (fast start's rewrite included).
    pub file: f64,
    /// Pictures encoded.
    pub pictures: u64,
}

impl Times {
    fn log(&self, total: f64) {
        let t = self;
        tracing::debug!(?t, total, "export times");
        if std::env::var_os("LIGHTAIR_EXPORT_PROFILE").is_some() {
            eprintln!(
                "export {:.3} s, {} pictures ({:.0}/s): sound first {:.3}, open {:.3}, draw {:.3}, convert {:.3}, \
                 behind {:.3}, gpu wait {:.3}, encode {:.3}, sound {:.3}, flush {:.3}, file {:.3}",
                total,
                t.pictures,
                t.pictures as f64 / total.max(1e-9),
                t.sound_first,
                t.open,
                t.draw,
                t.convert,
                t.behind,
                t.gpu_wait,
                t.encode,
                t.sound,
                t.flush,
                t.file
            );
        }
    }
}

fn secs(t: std::time::Instant) -> f64 {
    t.elapsed().as_secs_f64()
}

// ---------------------------------------------------------------------------------------------
// Writing: one file's tracks, from whichever thread the encoders hand packets on

/// A subtitle cue, its times from the export's start.
struct Cue {
    start_ns: i64,
    end_ns: i64,
    text: String,
}

/// The file being written once its video's format is known (VideoToolbox gives it with the first
/// picture); sound and cues wait until then.
struct Muxer {
    path: PathBuf,
    container: Box_,
    options: RecorderOptions,
    video: bool,
    audio: Option<AudioFormat>,
    /// The sound track's name and language (ISO 639-2), when the file carries several.
    audio_label: Option<(String, String)>,
    /// Further sound tracks (a dub's language each): format, name, language.
    extras: Vec<(AudioFormat, String, String)>,
    /// Their packets before the file is open: (which, data, pts).
    waiting_extra: Vec<(usize, Vec<u8>, i64)>,
    subtitles: Option<SubtitleFormat>,
    recorder: Option<Recorder>,
    waiting_audio: Vec<(Vec<u8>, i64)>,
    waiting_cues: Vec<Cue>,
    /// VP9 with alpha: the alpha picture for the next colour picture.
    alpha: Option<(i64, Vec<u8>)>,
    error: Option<String>,
    pictures: u64,
    /// Pictures (and their alpha) held until the sound has reached them, so the file stays
    /// interleaved while the sound is still being measured for its loudness; their bytes.
    held: std::collections::VecDeque<(EncodedVideo, Option<Vec<u8>>)>,
    held_bytes: usize,
    /// Where the sound written has reached (ns), and whether it's all written.
    audio_at: i64,
    audio_ended: bool,
    /// Chapters: (ns from the file's start, name).
    chapters: Vec<(i64, String)>,
}

/// The most pictures' bytes held for the sound: past it they're written as they come (the sound
/// then follows them in the file).
const HELD_MAX: usize = 128 << 20;

impl Muxer {
    fn audio_track(&self) -> usize {
        usize::from(self.video)
    }

    fn subtitle_track(&self) -> usize {
        usize::from(self.video) + usize::from(self.audio.is_some()) + self.extras.len()
    }

    fn open(&mut self, video: Option<VideoFormat>) -> Result<(), lightair_encode::Error> {
        let mut tracks = Vec::new();
        if let Some(v) = video {
            tracks.push(TrackSpec::new(TrackFormat::Video(v)));
        }
        if let Some(a) = &self.audio {
            let mut t = TrackSpec::new(TrackFormat::Audio(a.clone()));
            if let Some((name, language)) = &self.audio_label {
                t = t.named(name.clone());
                t.language = language.clone();
            }
            tracks.push(t);
        }
        for (a, name, language) in &self.extras {
            let mut t = TrackSpec::new(TrackFormat::Audio(a.clone())).named(name.clone());
            t.language = language.clone();
            tracks.push(t);
        }
        if let Some(s) = &self.subtitles {
            tracks.push(TrackSpec::new(TrackFormat::Subtitle(s.clone())).named("Captions"));
        }
        let mut r = Recorder::create(&self.path, self.container, tracks, self.options.clone())?;
        for (at, name) in &self.chapters {
            r.add_marker(*at, name.clone());
        }
        let at = self.audio_track();
        for (data, pts) in std::mem::take(&mut self.waiting_audio) {
            r.write(at, Packet::audio(&data, pts))?;
        }
        for (k, data, pts) in std::mem::take(&mut self.waiting_extra) {
            r.write(at + k, Packet::audio(&data, pts))?;
        }
        let st = self.subtitle_track();
        for c in std::mem::take(&mut self.waiting_cues) {
            r.write_cue(st, c.start_ns, c.end_ns, &c.text)?;
        }
        self.recorder = Some(r);
        Ok(())
    }

    fn video(&mut self, p: EncodedVideo) {
        if self.error.is_some() {
            return;
        }
        let r = (|| {
            if self.recorder.is_none() {
                let Some(f) = p.format.as_deref().cloned() else {
                    return Err(lightair_encode::Error::Mux("the encoder gave no stream format".into()));
                };
                self.open(Some(f))?;
            }
            let alpha = match self.alpha.take() {
                Some((pts, a)) if pts == p.pts_ns => Some(a),
                _ => None,
            };
            self.held_bytes += p.data.len() + alpha.as_ref().map_or(0, Vec::len);
            self.held.push_back((p, alpha));
            self.release()
        })();
        if let Err(e) = r {
            self.error = Some(e.to_string());
        }
    }

    /// Writes the pictures held that the sound has reached (all of them once it's ended, or when
    /// too many are held), in their order.
    fn release(&mut self) -> Result<(), lightair_encode::Error> {
        let waits = self.audio.is_some() && !self.audio_ended;
        while let Some((p, _)) = self.held.front() {
            if waits && p.dts_ns > self.audio_at && self.held_bytes <= HELD_MAX {
                break;
            }
            let (p, alpha) = self.held.pop_front().expect("there's one");
            self.held_bytes -= p.data.len() + alpha.as_ref().map_or(0, Vec::len);
            let rec = self.recorder.as_mut().expect("opened");
            self.pictures += 1;
            match alpha {
                Some(a) => rec.write_with_alpha(0, p.packet(), &a)?,
                None => rec.write(0, p.packet())?,
            }
        }
        Ok(())
    }

    fn audio(&mut self, data: &[u8], pts_ns: i64) -> Result<(), String> {
        let at = self.audio_track();
        self.audio_at = self.audio_at.max(pts_ns);
        match &mut self.recorder {
            Some(r) => {
                r.write(at, Packet::audio(data, pts_ns)).map_err(|e| e.to_string())?;
                self.release().map_err(|e| e.to_string())
            }
            None => {
                self.waiting_audio.push((data.to_vec(), pts_ns));
                Ok(())
            }
        }
    }

    /// A further sound track's packet (`k` from 1: the extras in order).
    fn audio_extra(&mut self, k: usize, data: &[u8], pts_ns: i64) -> Result<(), String> {
        let at = self.audio_track() + k;
        match &mut self.recorder {
            Some(r) => r.write(at, Packet::audio(data, pts_ns)).map_err(|e| e.to_string()),
            None => {
                self.waiting_extra.push((k, data.to_vec(), pts_ns));
                Ok(())
            }
        }
    }

    /// Sound for track `k` (0: the file's own sound; from 1: the extras).
    fn audio_to(&mut self, k: usize, data: &[u8], pts_ns: i64) -> Result<(), String> {
        if k == 0 { self.audio(data, pts_ns) } else { self.audio_extra(k, data, pts_ns) }
    }

    /// The sound is all written: the pictures held go in.
    fn end_audio(&mut self) -> Result<(), String> {
        self.audio_ended = true;
        if self.recorder.is_some() { self.release().map_err(|e| e.to_string()) } else { Ok(()) }
    }

    fn cue(&mut self, c: Cue) -> Result<(), String> {
        let st = self.subtitle_track();
        match &mut self.recorder {
            Some(r) => r.write_cue(st, c.start_ns, c.end_ns, &c.text).map_err(|e| e.to_string()),
            None => {
                self.waiting_cues.push(c);
                Ok(())
            }
        }
    }
}

type Shared = Arc<Mutex<Muxer>>;

fn lock(m: &Shared) -> std::sync::MutexGuard<'_, Muxer> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn sink_into(m: &Shared) -> lightair_encode::encoder::VideoSink {
    let m = m.clone();
    Box::new(move |out| match out {
        VideoOutput::Packet(p) => lock(&m).video(p),
        // the GPU's encoders on Windows drop a picture when they're behind: an export can't
        // lose one
        #[cfg(windows)]
        VideoOutput::Dropped { .. } => {
            lock(&m).error.get_or_insert_with(|| "the video encoder dropped a picture".into());
        }
        #[cfg(not(windows))]
        VideoOutput::Dropped { .. } => {}
        VideoOutput::Failed(e) => {
            let mut g = lock(&m);
            g.error.get_or_insert(e.to_string());
        }
    })
}

// ---------------------------------------------------------------------------------------------
// The GPU and the encoders' pictures

struct Gpu {
    device: wgpu::Device,
    queue: wgpu::Queue,
    converter: Converter,
}

/// macOS: Metal textures over an encoder's pixel buffers' planes, made once per IOSurface (the
/// encoder's pool hands the same buffers round).
#[cfg(target_os = "macos")]
mod vt_planes {
    use objc2::rc::Retained;
    use objc2::runtime::ProtocolObject;
    use objc2_core_foundation::CFRetained;
    use objc2_core_video::{
        CVPixelBuffer, CVPixelBufferGetHeightOfPlane, CVPixelBufferGetIOSurface, CVPixelBufferGetPlaneCount,
        CVPixelBufferGetWidthOfPlane, CVPixelBufferPool,
    };
    use objc2_metal::{MTLDevice, MTLPixelFormat, MTLTexture, MTLTextureDescriptor, MTLTextureType, MTLTextureUsage};

    pub struct Cache {
        entries: Vec<(usize, Vec<wgpu::Texture>)>,
    }

    fn mtl(format: wgpu::TextureFormat) -> MTLPixelFormat {
        use wgpu::TextureFormat as F;
        match format {
            F::R8Uint => MTLPixelFormat::R8Uint,
            F::Rg8Uint => MTLPixelFormat::RG8Uint,
            F::R16Uint => MTLPixelFormat::R16Uint,
            F::Rg16Uint => MTLPixelFormat::RG16Uint,
            F::Rgba16Uint => MTLPixelFormat::RGBA16Uint,
            _ => MTLPixelFormat::BGRA8Unorm,
        }
    }

    /// A new buffer from the encoder's pool.
    pub fn buffer(pool: &CVPixelBufferPool) -> Option<CFRetained<CVPixelBuffer>> {
        let mut out: *mut CVPixelBuffer = std::ptr::null_mut();
        let status = unsafe { CVPixelBufferPool::create_pixel_buffer(None, pool, std::ptr::NonNull::from(&mut out)) };
        if status != 0 {
            return None;
        }
        std::ptr::NonNull::new(out).map(|p| unsafe { CFRetained::from_raw(p) })
    }

    impl Cache {
        pub fn new() -> Cache {
            Cache { entries: Vec::new() }
        }

        /// The planes of `buffer` as render targets of `formats`, one per plane.
        pub fn planes(
            &mut self,
            device: &wgpu::Device,
            buffer: &CVPixelBuffer,
            formats: &[wgpu::TextureFormat],
        ) -> Option<Vec<wgpu::Texture>> {
            let surface = CVPixelBufferGetIOSurface(Some(buffer))?;
            let key = CFRetained::as_ptr(&surface).as_ptr() as usize;
            if let Some((_, t)) = self.entries.iter().find(|(k, _)| *k == key) {
                return Some(t.clone());
            }
            let planar = CVPixelBufferGetPlaneCount(buffer) > 0;
            let mut textures = Vec::new();
            for (i, f) in formats.iter().enumerate() {
                let (w, h) = if planar {
                    (CVPixelBufferGetWidthOfPlane(buffer, i) as u32, CVPixelBufferGetHeightOfPlane(buffer, i) as u32)
                } else {
                    (
                        objc2_core_video::CVPixelBufferGetWidth(buffer) as u32,
                        objc2_core_video::CVPixelBufferGetHeight(buffer) as u32,
                    )
                };
                let raw: Retained<ProtocolObject<dyn MTLTexture>> = {
                    let hal = unsafe { device.as_hal::<wgpu::hal::api::Metal>() }?;
                    let desc = unsafe {
                        MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
                            mtl(*f),
                            w as usize,
                            h as usize,
                            false,
                        )
                    };
                    desc.setUsage(MTLTextureUsage::RenderTarget | MTLTextureUsage::ShaderRead);
                    hal.raw_device().newTextureWithDescriptor_iosurface_plane(&desc, &surface, i)?
                };
                let hal_texture = unsafe {
                    wgpu::hal::metal::Device::texture_from_raw(
                        raw,
                        *f,
                        MTLTextureType::Type2D,
                        1,
                        1,
                        wgpu::hal::CopyExtent { width: w, height: h, depth: 1 },
                        None,
                    )
                };
                textures.push(unsafe {
                    device.create_texture_from_hal::<wgpu::hal::api::Metal>(
                        hal_texture,
                        &wgpu::TextureDescriptor {
                            label: Some("lightair-encoder-plane"),
                            size: wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
                            mip_level_count: 1,
                            sample_count: 1,
                            dimension: wgpu::TextureDimension::D2,
                            format: *f,
                            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
                            view_formats: &[],
                        },
                        wgpu::TextureUses::COLOR_TARGET,
                    )
                });
            }
            if self.entries.len() >= 32 {
                self.entries.remove(0);
            }
            self.entries.push((key, textures.clone()));
            Some(textures)
        }
    }
}

/// What a picture is made into, and by which encoder (one per export).
#[allow(clippy::large_enum_variant)]
enum VideoOut {
    #[cfg(target_os = "macos")]
    Toolbox {
        /// Made on the feeder's thread while the first frames are drawn (a session takes about
        /// 50 ms to start): here from the first picture on.
        encoder: Option<Arc<lightair_encode::apple::VideoEncoder>>,
        ready: Option<std::sync::mpsc::Receiver<Result<Arc<lightair_encode::apple::VideoEncoder>, String>>>,
        planes: vt_planes::Cache,
        passes: Vec<(Pass, wgpu::TextureFormat)>,
        /// Pictures converted on the GPU, to the feeder: it hands each to the encoder once the GPU
        /// has finished it, so drawing and converting the next frames overlaps encoding.
        feed: Option<std::sync::mpsc::SyncSender<Pending>>,
        feeder: Option<std::thread::JoinHandle<Fed>>,
    },
    /// Windows: the GPU's own encoder, fed its shared input textures.
    #[cfg(windows)]
    Hardware(win::Hardware),
    Vp9 {
        encoder: lightair_encode::software::vp9::Encoder,
        read: Readback,
        alpha: bool,
        ten_bit: bool,
    },
    Av1 {
        encoder: lightair_encode::software::av1::Encoder,
        read: Readback,
        ten_bit: bool,
    },
    Ffv1 {
        /// Made from the first two pictures (what it learns its initial states from), which
        /// wait in `held` until then.
        encoder: Option<lightair_encode::software::ffv1::Encoder>,
        opts: lightair_encode::software::ffv1::Options,
        held: Vec<(i64, Vec<u16>)>,
        read: Readback,
        alpha: bool,
    },
    Gif {
        writer: Option<lightair_encode::stills::gif::GifWriter>,
        read: Readback,
        /// Frames held until the palette is made from them.
        held: Vec<Vec<u8>>,
        path: PathBuf,
        opts: lightair_encode::stills::gif::GifOptions,
        delay_ns: i64,
        /// Frames in all: the palette is made from frames spread over them.
        total: u64,
    },
    Png {
        frames: lightair_encode::stills::png::PngSequence,
        read: Readback,
        wide: bool,
    },
}

/// Sound out.
enum AudioOut {
    Encoder(Box<dyn lightair_encode::AudioEncode>),
    Flac(lightair_encode::stills::flac::FlacEncoder),
    Pcm(Pcm, u32),
    Wav(lightair_encode::stills::wav::WavWriter),
    FlacFile(lightair_encode::stills::flac::FlacWriter),
}

/// One export being made.
struct Job {
    gpu: Gpu,
    size: (u32, u32),
    fps: (u32, u32),
    coding: Coding,
    video: Option<VideoOut>,
    /// The sound, made and encoded on its own thread.
    voice: Option<VoiceThread>,
    /// Further sound tracks (a dub's language each), each on its own thread.
    extra_voices: Vec<VoiceThread>,
    rate: u32,
    muxer: Option<Shared>,
    cues: Vec<Cue>,
    border: [f32; 4],
    times: Times,
}

impl Job {
    fn frame_ns(&self, i: u64) -> i64 {
        (i as i128 * 1_000_000_000 * self.fps.1 as i128 / self.fps.0.max(1) as i128) as i64
    }

    fn check(&self) -> Result<(), String> {
        match &self.muxer {
            Some(m) => match &lock(m).error {
                Some(e) => Err(e.clone()),
                None => Ok(()),
            },
            None => Ok(()),
        }
    }

    /// Encodes the frame drawn into `frame` as picture `i`.
    fn picture(&mut self, frame: &wgpu::Texture, pts: i64, keyframe: bool) -> Result<(), String> {
        let place = Place::fit((frame.width(), frame.height()), self.size);
        let Some(video) = &mut self.video else { return Ok(()) };
        // (timed on the VideoToolbox path only)
        #[cfg_attr(not(target_os = "macos"), allow(unused_variables))]
        let t0 = std::time::Instant::now();
        self.times.pictures += 1;
        let g = &mut self.gpu;
        // (written to by reference only for VideoToolbox's buffers)
        #[cfg_attr(not(target_os = "macos"), allow(unused_mut))]
        let mut enc = g.device.create_command_encoder(&Default::default());
        match video {
            #[cfg(target_os = "macos")]
            VideoOut::Toolbox { encoder, ready, planes, passes, feed, .. } => {
                if encoder.is_none() {
                    let made = ready.take().ok_or("the video encoder wouldn't start")?.recv();
                    *encoder = Some(made.map_err(|_| "the video encoder wouldn't start".to_string())??);
                }
                let encoder = encoder.as_ref().expect("made");
                let pool = encoder.pixel_buffer_pool().ok_or("the encoder has no pixel buffers")?;
                let buffer = vt_planes::buffer(&pool).ok_or("the encoder gave no pixel buffer")?;
                let formats: Vec<wgpu::TextureFormat> = passes.iter().map(|(_, f)| *f).collect();
                let textures = planes
                    .planes(&g.device, &buffer, &formats)
                    .ok_or("the encoder's pixel buffer can't be drawn into")?;
                let targets: Vec<crate::to_yuv::Target> = passes
                    .iter()
                    .zip(&textures)
                    .map(|((pass, _), texture)| crate::to_yuv::Target::whole(*pass, texture))
                    .collect();
                g.converter.convert(&g.queue, &mut enc, frame, &self.coding, &place, self.border, &targets);
                // the picture must be whole before the encoder reads it: the feeder hands it over
                // once the GPU says so, the next frames drawn meanwhile
                let index = g.queue.submit([enc.finish()]);
                self.times.convert += secs(t0);
                let t0 = std::time::Instant::now();
                let feed = feed.as_ref().ok_or("the encoder has stopped")?;
                // (waits here when the encoder is that far behind)
                feed.send(Pending { buffer: PixelBuffer(buffer), pts, keyframe, index })
                    .map_err(|_| "the encoder has stopped".to_string())?;
                self.times.behind += secs(t0);
            }
            #[cfg(windows)]
            VideoOut::Hardware(hw) => {
                drop(enc);
                let muxer = self.muxer.clone();
                let failed = move || muxer.as_ref().and_then(|m| lock(m).error.clone());
                hw.picture(g, frame, &self.coding, &place, self.border, pts, keyframe, &failed)?;
            }
            VideoOut::Vp9 { encoder, read, alpha, ten_bit } => {
                let planes = convert_read(g, enc, frame, &self.coding, &place, self.border, read)?;
                use lightair_encode::software::vp9::Frame;
                let (w, h) = (planes[0].width as usize, planes[0].height as usize);
                if *ten_bit {
                    let (y, uv) = (planes[0].u16s(), planes[1].u16s());
                    let f = Frame::P010 { y: &y, uv: &uv, y_stride: w, uv_stride: planes[1].width as usize * 2 };
                    encoder.encode(f, pts, keyframe).map_err(|e| e.to_string())?;
                } else if *alpha {
                    let (u, v) = split_uv(&planes[1].data);
                    let cw = planes[1].width as usize;
                    let f = Frame::I420A {
                        y: &planes[0].data,
                        u: &u,
                        v: &v,
                        a: &planes[2].data,
                        y_stride: w,
                        uv_stride: cw,
                        a_stride: w,
                    };
                    encoder.encode(f, pts, keyframe).map_err(|e| e.to_string())?;
                } else {
                    let f = Frame::Nv12 {
                        y: &planes[0].data,
                        uv: &planes[1].data,
                        y_stride: w,
                        uv_stride: planes[1].width as usize * 2,
                    };
                    encoder.encode(f, pts, keyframe).map_err(|e| e.to_string())?;
                }
                let _ = h;
            }
            VideoOut::Av1 { encoder, read, ten_bit } => {
                let planes = convert_read(g, enc, frame, &self.coding, &place, self.border, read)?;
                use lightair_encode::software::av1::Frame;
                let w = planes[0].width as usize;
                let cw = planes[1].width as usize;
                if *ten_bit {
                    let (y, uv) = (planes[0].u16s(), planes[1].u16s());
                    encoder
                        .encode(Frame::P010 { y: &y, uv: &uv, y_stride: w, uv_stride: cw * 2 }, pts, keyframe)
                        .map_err(|e| e.to_string())?;
                } else {
                    let f = Frame::Nv12 { y: &planes[0].data, uv: &planes[1].data, y_stride: w, uv_stride: cw * 2 };
                    encoder.encode(f, pts, keyframe).map_err(|e| e.to_string())?;
                }
            }
            VideoOut::Ffv1 { encoder, opts, held, read, alpha } => {
                let planes = convert_read(g, enc, frame, &self.coding, &place, self.border, read)?;
                let px = planes[0].u16s();
                let w = planes[0].width as usize;
                let _ = alpha;
                match encoder {
                    Some(e) => ffv1_emit(e, &px, w, pts, self.fps, self.muxer.as_ref())?,
                    None => {
                        held.push((pts, px));
                        if held.len() == 2 {
                            ffv1_start(encoder, opts, held, w, self.fps, self.muxer.as_ref())?;
                        }
                    }
                }
            }
            VideoOut::Gif { writer, read, held, path, opts, delay_ns, total } => {
                let planes = convert_read(g, enc, frame, &self.coding, &place, self.border, read)?;
                let rgba = planes.into_iter().next().map(|p| p.data).unwrap_or_default();
                match writer {
                    Some(w) => w.add_frame(&rgba, *delay_ns).map_err(|e| e.to_string())?,
                    None => {
                        held.push(rgba);
                        // a palette from the first frames, once they're here
                        if held.len() as u64 >= (*total).min(GIF_HELD) {
                            open_gif(writer, held, path, opts, *delay_ns)?;
                        }
                    }
                }
            }
            VideoOut::Png { frames, read, wide } => {
                let planes = convert_read(g, enc, frame, &self.coding, &place, self.border, read)?;
                let p = &planes[0];
                if *wide {
                    frames.push_rgba16(p.width, p.height, &p.u16s()).map_err(|e| e.to_string())?;
                } else {
                    frames.push_rgba8(p.width, p.height, &p.data).map_err(|e| e.to_string())?;
                }
            }
        }
        Ok(())
    }

    /// Cues whose start the pictures have reached (`until_ns`; `None`: all).
    fn cues_to(&mut self, until_ns: Option<i64>) -> Result<(), String> {
        let Some(m) = &self.muxer else { return Ok(()) };
        while self.cues.first().is_some_and(|c| until_ns.is_none_or(|u| c.start_ns <= u)) {
            let c = self.cues.remove(0);
            lock(m).cue(c)?;
        }
        Ok(())
    }

    fn finish(mut self) -> Result<Times, String> {
        let t0 = std::time::Instant::now();
        // the pictures still inside the encoders
        match self.video.take() {
            #[cfg(target_os = "macos")]
            Some(VideoOut::Toolbox { mut encoder, mut ready, mut feed, mut feeder, .. }) => {
                // (no picture came: the encoder as it was made)
                if encoder.is_none() {
                    encoder = ready.take().and_then(|r| r.recv().ok()).and_then(Result::ok);
                }
                // the feeder hands over what it has, then stops
                drop(feed.take());
                if let Some(fed) = feeder.take().and_then(|f| f.join().ok()) {
                    self.times.gpu_wait += fed.gpu_wait;
                    self.times.encode += fed.encode;
                }
                if let Some(e) = encoder {
                    e.flush();
                }
            }
            #[cfg(windows)]
            Some(VideoOut::Hardware(hw)) => {
                let (convert, behind, encode) = hw.finish()?;
                self.times.convert += convert;
                self.times.behind += behind;
                self.times.encode += encode;
            }
            Some(VideoOut::Vp9 { encoder, .. }) => encoder.finish().map_err(|e| e.to_string())?,
            Some(VideoOut::Av1 { encoder, .. }) => encoder.finish().map_err(|e| e.to_string())?,
            Some(VideoOut::Ffv1 { mut encoder, opts, mut held, read, .. }) => {
                // an export of a single picture
                if encoder.is_none() && !held.is_empty() {
                    let w = read.textures[0].1.width() as usize;
                    ffv1_start(&mut encoder, &opts, &mut held, w, self.fps, self.muxer.as_ref())?;
                }
            }
            Some(VideoOut::Gif { mut writer, mut held, path, opts, delay_ns, .. }) => {
                if writer.is_none() {
                    open_gif(&mut writer, &mut held, &path, &opts, delay_ns)?;
                }
                if let Some(w) = writer {
                    w.finish().map_err(|e| e.to_string())?;
                }
            }
            _ => {}
        }
        self.check()?;
        // the sound's thread finishes what's left of it
        let sounded = match self.voice.as_mut().and_then(|v| v.thread.take()) {
            Some(t) => {
                let (sounded, first, made) = t.join().map_err(|_| "the sound's thread failed".to_string())??;
                self.times.sound_first += first;
                self.times.sound += made;
                sounded
            }
            None => 0,
        };
        // the further sound tracks' threads, and how long each came out
        let mut extra_lengths = Vec::new();
        for v in self.extra_voices.iter_mut() {
            if let Some(t) = v.thread.take() {
                let (n, ..) = t.join().map_err(|_| "a sound track's thread failed".to_string())??;
                extra_lengths.push(n);
            }
        }
        self.cues_to(None)?;
        self.times.flush += secs(t0);
        let t0 = std::time::Instant::now();
        if let Some(m) = self.muxer.take() {
            let mut m = Arc::try_unwrap(m)
                .map_err(|_| "the file is still in use".to_string())?
                .into_inner()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(e) = m.error.take() {
                return Err(e);
            }
            if m.recorder.is_some() {
                m.end_audio()?;
            }
            if m.recorder.is_none() {
                // nothing but sound and captions (a sound file, or pictures that never came)
                if m.video {
                    return Err("no picture was encoded".into());
                }
                m.open(None).map_err(|e| e.to_string())?;
            }
            let at = m.audio_track();
            let mut r = m.recorder.take().expect("opened");
            if m.audio.is_some() {
                r.set_audio_length(at, sounded);
                for (k, n) in extra_lengths.iter().enumerate() {
                    r.set_audio_length(at + 1 + k, *n);
                }
            }
            r.finish().map_err(|e| e.to_string())?;
        }
        self.times.file += secs(t0);
        Ok(self.times)
    }
}

/// The sound's side of an export: where it comes from and where it goes.
struct Voice {
    /// Its track: 0 the file's own sound, from 1 a further one (a dub's language).
    track: usize,
    audio: Option<AudioOut>,
    sound: Option<Box<dyn Sound>>,
    /// Frames of sound given so far, its rate and channels.
    sounded: u64,
    rate: u32,
    channels: u32,
    muxer: Option<Shared>,
}

impl Voice {
    /// Sound up to frame `until` (at its rate); false once the sound has ended.
    fn sound_to(&mut self, until: u64) -> Result<bool, String> {
        let Some(sound) = &mut self.sound else { return Ok(false) };
        while self.sounded < until {
            let want = (until - self.sounded) as usize;
            let Some(piece) = sound.read(want) else { return Ok(false) };
            let pts = (self.sounded as i128 * 1_000_000_000 / self.rate.max(1) as i128) as i64;
            self.sounded += (piece.len() / self.channels.max(1) as usize) as u64;
            match &mut self.audio {
                Some(AudioOut::Encoder(e)) => {
                    let packets = e.encode(&piece, pts).map_err(|e| e.to_string())?;
                    let m = self.muxer.as_ref().ok_or("no file")?;
                    let mut m = lock(m);
                    for p in packets {
                        m.audio_to(self.track, &p.data, p.pts_ns)?;
                    }
                }
                Some(AudioOut::Flac(e)) => {
                    let frames = e.push_f32(&piece).map_err(|e| e.to_string())?;
                    let m = self.muxer.as_ref().ok_or("no file")?;
                    let mut m = lock(m);
                    for f in frames {
                        let pts = (f.start_frame as i128 * 1_000_000_000 / self.rate.max(1) as i128) as i64;
                        m.audio_to(self.track, &f.data, pts)?;
                    }
                }
                Some(AudioOut::Pcm(pcm, _)) => {
                    let data = pcm_bytes(*pcm, &piece);
                    let m = self.muxer.as_ref().ok_or("no file")?;
                    lock(m).audio_to(self.track, &data, pts)?;
                }
                Some(AudioOut::Wav(w)) => w.write_f32(&piece).map_err(|e| e.to_string())?,
                Some(AudioOut::FlacFile(w)) => w.write_f32(&piece).map_err(|e| e.to_string())?,
                None => {}
            }
        }
        Ok(true)
    }

    /// What the encoder holds, into the file; the frames of sound given.
    fn finish(mut self) -> Result<u64, String> {
        match self.audio.take() {
            Some(AudioOut::Encoder(mut e)) => {
                let packets = e.flush().map_err(|e| e.to_string())?;
                if let Some(m) = &self.muxer {
                    let mut m = lock(m);
                    for p in packets {
                        m.audio_to(self.track, &p.data, p.pts_ns)?;
                    }
                }
            }
            Some(AudioOut::Flac(mut e)) => {
                let frames = e.finish().map_err(|e| e.to_string())?;
                if let Some(m) = &self.muxer {
                    let mut m = lock(m);
                    for f in frames {
                        let pts = (f.start_frame as i128 * 1_000_000_000 / self.rate.max(1) as i128) as i64;
                        m.audio_to(self.track, &f.data, pts)?;
                    }
                }
            }
            Some(AudioOut::Wav(w)) => {
                w.finish().map_err(|e| e.to_string())?;
            }
            Some(AudioOut::FlacFile(w)) => {
                w.finish().map_err(|e| e.to_string())?;
            }
            _ => {}
        }
        // (the file's own sound ending lets the pictures held go in; a further track's doesn't)
        if self.track == 0
            && let Some(m) = &self.muxer
        {
            lock(m).end_audio()?;
        }
        Ok(self.sounded)
    }
}

/// The frames of sound given, and the seconds spent measuring it and making it.
type Voiced = (u64, f64, f64);

/// How far the sound may go (frames at its rate), and whether the pictures are all made (or the
/// export has stopped).
#[derive(Default)]
struct Pace {
    until: u64,
    done: bool,
    stop: bool,
}

/// The sound made on a thread of its own: first measured for its loudness (while the first
/// pictures are made), then mixed and encoded a second ahead of the pictures, so the file stays
/// interleaved. Its result: the frames given, and the seconds spent measuring and making it.
struct VoiceThread {
    pace: Arc<(Mutex<Pace>, std::sync::Condvar)>,
    thread: Option<std::thread::JoinHandle<Result<Voiced, String>>>,
}

impl VoiceThread {
    fn start(mut voice: Voice) -> Result<VoiceThread, String> {
        let pace = Arc::new((Mutex::new(Pace::default()), std::sync::Condvar::new()));
        let p = pace.clone();
        let muxer = voice.muxer.clone();
        let thread = std::thread::Builder::new()
            .name("lightair-export-sound".into())
            .spawn(move || {
                let t0 = std::time::Instant::now();
                if let Some(s) = voice.sound.as_mut() {
                    s.prepare();
                }
                let first = secs(t0);
                let t0 = std::time::Instant::now();
                let r = (|| {
                    loop {
                        let (until, done) = {
                            let (m, cv) = &*p;
                            let mut g = m.lock().unwrap_or_else(|e| e.into_inner());
                            while g.until <= voice.sounded && !g.done && !g.stop {
                                g = cv.wait(g).unwrap_or_else(|e| e.into_inner());
                            }
                            if g.stop {
                                return Err("stopped".to_string());
                            }
                            (g.until, g.done)
                        };
                        let more = voice.sound_to(until)?;
                        if !more || (done && voice.sounded >= until) {
                            break;
                        }
                    }
                    voice.finish()
                })();
                if let (Err(e), Some(m)) = (&r, &muxer) {
                    lock(m).error.get_or_insert(e.clone());
                }
                r.map(|sounded| (sounded, first, secs(t0)))
            })
            .map_err(|e| e.to_string())?;
        Ok(VoiceThread { pace, thread: Some(thread) })
    }

    /// The sound may go up to frame `until`; `done`: to its end.
    fn allow(&self, until: u64, done: bool) {
        let (m, cv) = &*self.pace;
        let mut g = m.lock().unwrap_or_else(|e| e.into_inner());
        g.until = g.until.max(until);
        g.done |= done;
        cv.notify_one();
    }
}

impl Drop for VoiceThread {
    /// An export given up: the sound's thread stops where it is.
    fn drop(&mut self) {
        if self.thread.is_some() {
            let (m, cv) = &*self.pace;
            m.lock().unwrap_or_else(|e| e.into_inner()).stop = true;
            cv.notify_one();
        }
    }
}

/// macOS: a picture in an encoder's buffer, waiting for the GPU to finish it.
#[cfg(target_os = "macos")]
struct Pending {
    buffer: PixelBuffer,
    pts: i64,
    keyframe: bool,
    /// The GPU work that fills it.
    index: wgpu::SubmissionIndex,
}

/// An encoder's pixel buffer handed to the feeder's thread.
#[cfg(target_os = "macos")]
struct PixelBuffer(objc2_core_foundation::CFRetained<objc2_core_video::CVPixelBuffer>);

// SAFETY: a pixel buffer is reference counted atomically; once the GPU has finished filling it
// only the encoder reads it
#[cfg(target_os = "macos")]
unsafe impl Send for PixelBuffer {}

/// How many converted pictures may wait for the feeder before the export waits for it: enough to
/// keep the encoder busy while a frame is drawn and the sound made, few enough to hold the
/// encoder's buffers to a handful.
#[cfg(target_os = "macos")]
const FEED_DEPTH: usize = 6;

/// What the feeder's thread spent its time on.
#[cfg(target_os = "macos")]
#[derive(Default)]
struct Fed {
    gpu_wait: f64,
    encode: f64,
}

/// The encoder made on the feeder's thread, or why it couldn't be.
#[cfg(target_os = "macos")]
type Made = std::sync::mpsc::Receiver<Result<Arc<lightair_encode::apple::VideoEncoder>, String>>;

/// macOS: the encoder's feeder: on its own thread, the encoder made (sent back once it's ready),
/// then each converted picture in order handed to it once the GPU has finished it (the encoder's
/// call blocks while it's busy, so the export's thread goes on drawing meanwhile). A failure goes
/// into the file's error.
#[cfg(target_os = "macos")]
fn start_feeder(
    device: wgpu::Device,
    settings: lightair_encode::encoder::VideoSettings,
    muxer: Shared,
) -> Result<(std::sync::mpsc::SyncSender<Pending>, Made, std::thread::JoinHandle<Fed>), String> {
    let (tx, rx) = std::sync::mpsc::sync_channel::<Pending>(FEED_DEPTH);
    let (made_tx, made) = std::sync::mpsc::sync_channel(1);
    let thread = std::thread::Builder::new()
        .name("lightair-export-feeder".into())
        .spawn(move || {
            let mut fed = Fed::default();
            let encoder = lightair_encode::apple::VideoEncoder::new(settings, sink_into(&muxer))
                .map_err(|e| e.to_string())
                .and_then(|e| match e.pixel_buffer_pool() {
                    Some(_) => Ok(Arc::new(e)),
                    None => Err("the video encoder has no pixel buffer pool".to_string()),
                });
            let encoder = match encoder {
                Ok(e) => {
                    let _ = made_tx.send(Ok(e.clone()));
                    e
                }
                Err(e) => {
                    let _ = made_tx.send(Err(e));
                    return fed;
                }
            };
            let mut failed = false;
            for p in rx {
                if failed {
                    continue;
                }
                let t0 = std::time::Instant::now();
                let ready = device.poll(wgpu::PollType::Wait { submission_index: Some(p.index), timeout: None });
                fed.gpu_wait += secs(t0);
                let t0 = std::time::Instant::now();
                let r = match ready {
                    Ok(_) => encoder.encode(&p.buffer.0, p.pts, p.keyframe).map_err(|e| e.to_string()),
                    Err(e) => Err(e.to_string()),
                };
                fed.encode += secs(t0);
                if let Err(e) = r {
                    lock(&muxer).error.get_or_insert(e);
                    failed = true;
                }
            }
            fed
        })
        .map_err(|e| e.to_string())?;
    Ok((tx, made, thread))
}

/// Frames a GIF holds before its palette is made.
const GIF_HELD: u64 = 8;

/// One picture to the FFV1 track (opened on the first).
fn ffv1_emit(
    encoder: &lightair_encode::software::ffv1::Encoder,
    px: &[u16],
    w: usize,
    pts: i64,
    fps: (u32, u32),
    muxer: Option<&Arc<Mutex<Muxer>>>,
) -> Result<(), String> {
    let mut data = Vec::new();
    encoder
        .encode(&lightair_encode::software::ffv1::Input::Rgba16 { data: px, stride: w * 4 }, &mut data)
        .map_err(|e| e.to_string())?;
    let m = muxer.ok_or("no file")?;
    let mut m = lock(m);
    let ev = EncodedVideo { data, pts_ns: pts, dts_ns: pts, keyframe: true, codec: VCodec::Ffv1, format: None };
    if m.recorder.is_none() {
        // R'G'B' coded as it is: the identity matrix, full range
        let rgb = Color { matrix: 0, full_range: true, ..EXPORT_COLOR };
        let f = encoder.format(fps, rgb);
        m.open(Some(f)).map_err(|e| e.to_string())?;
    }
    m.video(ev);
    Ok(())
}

/// Builds the FFV1 encoder from the pictures held (the first two, or the only one) and writes
/// them.
fn ffv1_start(
    slot: &mut Option<lightair_encode::software::ffv1::Encoder>,
    opts: &lightair_encode::software::ffv1::Options,
    held: &mut Vec<(i64, Vec<u16>)>,
    w: usize,
    fps: (u32, u32),
    muxer: Option<&Arc<Mutex<Muxer>>>,
) -> Result<(), String> {
    use lightair_encode::software::ffv1::{Encoder, Input};
    fn input(px: &[u16], w: usize) -> Input<'_> {
        Input::Rgba16 { data: px, stride: w * 4 }
    }
    let encoder = match held.as_slice() {
        [(_, a), (_, b)] => Encoder::with_samples(opts.clone(), &input(a, w), Some(&input(b, w))),
        [(_, a)] => Encoder::with_sample(opts.clone(), &input(a, w)),
        _ => return Ok(()),
    }
    .map_err(|e| e.to_string())?;
    for (pts, px) in held.drain(..) {
        ffv1_emit(&encoder, &px, w, pts, fps, muxer)?;
    }
    *slot = Some(encoder);
    Ok(())
}

fn open_gif(
    writer: &mut Option<lightair_encode::stills::gif::GifWriter>,
    held: &mut Vec<Vec<u8>>,
    path: &Path,
    opts: &lightair_encode::stills::gif::GifOptions,
    delay_ns: i64,
) -> Result<(), String> {
    let training: Vec<&[u8]> = held.iter().map(Vec::as_slice).collect();
    let mut w =
        lightair_encode::stills::gif::GifWriter::global(path, opts.clone(), &training).map_err(|e| e.to_string())?;
    for f in held.drain(..) {
        w.add_frame(&f, delay_ns).map_err(|e| e.to_string())?;
    }
    *writer = Some(w);
    Ok(())
}

fn convert_read(
    g: &mut Gpu,
    mut enc: wgpu::CommandEncoder,
    frame: &wgpu::Texture,
    coding: &Coding,
    place: &Place,
    border: [f32; 4],
    read: &Readback,
) -> Result<Vec<crate::to_yuv::Plane>, String> {
    g.converter.convert(&g.queue, &mut enc, frame, coding, place, border, &read.targets());
    read.copy(&mut enc);
    g.queue.submit([enc.finish()]);
    read.read(&g.device).ok_or_else(|| "the picture couldn't be read back".to_string())
}

fn split_uv(uv: &[u8]) -> (Vec<u8>, Vec<u8>) {
    let pairs = uv.as_chunks::<2>().0;
    (pairs.iter().map(|p| p[0]).collect(), pairs.iter().map(|p| p[1]).collect())
}

fn pcm_bytes(pcm: Pcm, samples: &[f32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(samples.len() * pcm.bytes() as usize);
    for s in samples {
        let v = s.clamp(-1.0, 1.0);
        match pcm {
            Pcm::S16 => out.extend_from_slice(&((v * 32_767.0).round() as i16).to_le_bytes()),
            Pcm::S24 => out.extend_from_slice(&((v * 8_388_607.0).round() as i32).to_le_bytes()[..3]),
            Pcm::S32 => out.extend_from_slice(&((v as f64 * 2_147_483_647.0).round() as i32).to_le_bytes()),
            Pcm::F32 => out.extend_from_slice(&s.to_le_bytes()),
        }
    }
    out
}

// ---------------------------------------------------------------------------------------------
// Choosing the encoders

fn container_of(c: Container) -> Option<Box_> {
    match c {
        Container::Mp4 => Some(Box_::Mp4),
        Container::Mov => Some(Box_::Mov),
        Container::Mkv => Some(Box_::Mkv),
        Container::WebM => Some(Box_::WebM),
        Container::M4a | Container::Mp3 => Some(Box_::M4a),
        _ => None,
    }
}

/// The settings' video bitrate, kbps (for encoders given one even in constant quality).
fn kbps_of(s: &ExportSettings, size: (u32, u32), fps: f64) -> u32 {
    match s.rate {
        Rate::Bitrate(k) => k,
        Rate::Quality(_) => {
            s.estimate(size, fps, 1000).map_or(8_000, |b| ((b * 8 / 1000) as u32).max(500)).min(400_000)
        }
    }
}

fn video_settings(
    codec: VCodec,
    s: &ExportSettings,
    size: (u32, u32),
    fps: (u32, u32),
    input: InputFormat,
) -> VideoSettings {
    let f = fps.0 as f64 / fps.1.max(1) as f64;
    let mut v = VideoSettings::recording(codec, size.0, size.1, 30, kbps_of(s, size, f));
    v.fps_num = fps.0;
    v.fps_den = fps.1;
    v.realtime = false;
    v.allow_reordering = true;
    v.input = input;
    v.color = EXPORT_COLOR;
    // (software only when the machine has no media engine for it)
    v.hardware = Hardware::Prefer;
    v.quality = quality_of(codec, s.rate);
    if let Rate::Bitrate(k) = s.rate {
        v.max_bitrate_kbps = Some(k * 3 / 2);
    }
    v.keyframe_interval_s = 2.0;
    v
}

/// The planes and passes for an encoder input format.
#[cfg(target_os = "macos")]
fn passes_of(input: InputFormat) -> (Vec<(Pass, wgpu::TextureFormat)>, Coding) {
    use wgpu::TextureFormat as F;
    let c = EXPORT_COLOR;
    match input {
        InputFormat::Nv12 => {
            (vec![(Pass::Luma, F::R8Uint), (Pass::Chroma, F::Rg8Uint)], Coding::ycbcr(c, 8, 8, (2, 2)))
        }
        InputFormat::P010 => {
            (vec![(Pass::Luma, F::R16Uint), (Pass::Chroma, F::Rg16Uint)], Coding::ycbcr(c, 10, 16, (2, 2)))
        }
        InputFormat::P210 => {
            (vec![(Pass::Luma, F::R16Uint), (Pass::Chroma, F::Rg16Uint)], Coding::ycbcr(c, 10, 16, (2, 1)))
        }
        InputFormat::P410 => {
            (vec![(Pass::Luma, F::R16Uint), (Pass::Chroma, F::Rg16Uint)], Coding::ycbcr(c, 10, 16, (1, 1)))
        }
        InputFormat::P216 => {
            (vec![(Pass::Luma, F::R16Uint), (Pass::Chroma, F::Rg16Uint)], Coding::ycbcr(c, 16, 16, (2, 1)))
        }
        InputFormat::P416 => {
            (vec![(Pass::Luma, F::R16Uint), (Pass::Chroma, F::Rg16Uint)], Coding::ycbcr(c, 16, 16, (1, 1)))
        }
        InputFormat::Ayuv16 => (vec![(Pass::Aycc, F::Rgba16Uint)], Coding::ycbcr(c, 16, 16, (1, 1))),
        InputFormat::Bgra => (vec![(Pass::RgbaUnorm, F::Bgra8Unorm)], Coding::rgba(8, false, false)),
    }
}

/// Whether this build and platform can make `s` (an error says what it can't).
pub fn supported(s: &ExportSettings) -> Result<(), String> {
    let c = s.container;
    if c.has_video() {
        match s.video {
            VideoCodec::H264 | VideoCodec::Hevc | VideoCodec::ProRes if cfg!(target_os = "macos") => {}
            // the GPU's encoder (no ProRes encoder on Windows: decision D2)
            VideoCodec::H264 | VideoCodec::Hevc if cfg!(windows) => {}
            VideoCodec::Vp9 | VideoCodec::Av1 | VideoCodec::Gif | VideoCodec::Png => {}
            VideoCodec::Ffv1 if crate::exporter::FFV1_READY => {}
            v => return Err(format!("{} isn't exported natively on this platform yet", v.name())),
        }
    }
    if let Some(a) = s.audio.filter(|_| c.has_audio()) {
        match a {
            AudioCodec::Mp3 => {}
            AudioCodec::Aac | AudioCodec::Opus if cfg!(any(target_os = "macos", windows)) => {}
            AudioCodec::Alac if cfg!(target_os = "macos") || c == Container::Mkv => {}
            AudioCodec::Pcm16 | AudioCodec::Pcm24 | AudioCodec::Flac => {}
            a => return Err(format!("{} isn't encoded natively on this platform yet", a.name())),
        }
    }
    Ok(())
}

fn audio_out(s: &ExportSettings, codec: AudioCodec, format: Format, target: &Path) -> Result<AudioOut, String> {
    let (rate, ch) = (format.rate, format.channels as u32);
    let e = |e: lightair_encode::Error| e.to_string();
    Ok(match (s.container, codec) {
        (Container::Wav, AudioCodec::Pcm16) => AudioOut::Wav(
            lightair_encode::stills::wav::WavWriter::create(
                target,
                lightair_encode::stills::wav::WavFormat::Int16,
                rate,
                ch,
                true,
            )
            .map_err(e)?,
        ),
        (Container::Wav, _) => AudioOut::Wav(
            lightair_encode::stills::wav::WavWriter::create(
                target,
                lightair_encode::stills::wav::WavFormat::Int24,
                rate,
                ch,
                false,
            )
            .map_err(e)?,
        ),
        (Container::Flac, _) => AudioOut::FlacFile(
            lightair_encode::stills::flac::FlacWriter::create(target, rate, ch, 24, 4096).map_err(e)?,
        ),
        (_, AudioCodec::Pcm16) => AudioOut::Pcm(Pcm::S16, ch),
        (_, AudioCodec::Pcm24) => AudioOut::Pcm(Pcm::S24, ch),
        (_, AudioCodec::Flac) => {
            AudioOut::Flac(lightair_encode::stills::flac::FlacEncoder::new(rate, ch, 24, 4096).map_err(e)?)
        }
        #[cfg(any(target_os = "macos", target_os = "ios"))]
        (_, codec) => {
            use lightair_encode::apple::{AudioEncoder, AudioSettings};
            let mut a = match codec {
                AudioCodec::Alac => AudioSettings::alac(rate, ch, 24),
                AudioCodec::Opus => AudioSettings::opus(s.audio_kbps.clamp(32, 256)),
                _ => AudioSettings::aac(s.audio_kbps.clamp(64, 320)),
            };
            a.sample_rate = rate;
            a.channels = ch;
            AudioOut::Encoder(Box::new(AudioEncoder::new(a).map_err(e)?))
        }
        #[cfg(windows)]
        (_, codec) => {
            use lightair_encode::encoder::AudioSettings;
            let mut a = match codec {
                AudioCodec::Opus => AudioSettings::opus(s.audio_kbps.clamp(32, 256)),
                _ => AudioSettings::aac(s.audio_kbps.clamp(64, 192)),
            };
            a.sample_rate = rate;
            a.channels = ch;
            AudioOut::Encoder(Box::new(lightair_encode::windows::AudioEncoder::new(a).map_err(e)?))
        }
        #[cfg(all(feature = "android", target_os = "android"))]
        (_, AudioCodec::Aac) => {
            let mut a = lightair_encode::encoder::AudioSettings::aac(s.audio_kbps.clamp(64, 320));
            a.sample_rate = rate;
            a.channels = ch;
            AudioOut::Encoder(Box::new(lightair_encode::android::AudioEncoder::new(&a).map_err(e)?))
        }
        #[cfg(not(any(target_os = "macos", target_os = "ios", windows)))]
        (_, codec) => return Err(format!("{} isn't encoded on this platform", codec.name())),
    })
}

/// The track format of an export's sound (what the file's header says).
fn audio_format(out: &AudioOut, rate: u32) -> Option<AudioFormat> {
    match out {
        AudioOut::Encoder(e) => Some(e.format().clone()),
        AudioOut::Flac(e) => Some(e.format()),
        AudioOut::Pcm(p, ch) => Some(AudioFormat::pcm(*p, rate, *ch)),
        _ => None,
    }
}

/// The times (ms, from the sequence's start) where pictures cut: clips starting or ending on a
/// visible video track.
fn cuts(seq: &crate::sequence::Sequence) -> Vec<u64> {
    let mut out: Vec<u64> = seq
        .tracks
        .iter()
        .filter(|t| t.kind == crate::sequence::TrackKind::Video && !t.hidden)
        .flat_map(|t| t.clips.iter().flat_map(|c| [c.start_ms, c.end_ms()]))
        .collect();
    out.sort_unstable();
    out.dedup();
    out
}

/// Exports `start..end` of the renderer's sequence into `out` as `settings` say, on Lightair's
/// own encoders. Where it went (PNG frames: the folder).
pub fn export(
    r: &mut SequenceRenderer,
    out: &Path,
    settings: &ExportSettings,
    range: (u64, u64),
    progress: &mut dyn FnMut(f32) -> bool,
) -> Result<(), Failure> {
    export_languages(r, out, settings, range, None, progress)
}

/// [`export`] with a sound track for each language: `languages` names the file's own sound
/// (as the sequence plays it: name, ISO 639-2) and each further one (the sequence's
/// [`crate::sequence::Sequence::language`] code, a name, ISO 639-2), each mixed with that
/// language's dubs ([`crate::dub`]).
#[allow(clippy::type_complexity)]
pub fn export_languages(
    r: &mut SequenceRenderer,
    out: &Path,
    settings: &ExportSettings,
    (start, end): (u64, u64),
    languages: Option<((String, String), Vec<(Option<String>, String, String)>)>,
    progress: &mut dyn FnMut(f32) -> bool,
) -> Result<(), Failure> {
    supported(settings).map_err(before)?;
    let s = settings.migrated();
    let seq = r.sequence().clone();
    let total_ms = (end - start).max(1);
    let fps = rate_of(s.fps_for(seq.fps));
    let fps_f = fps.0 as f64 / fps.1 as f64;
    let target = s.target(out);
    let started_at = std::time::Instant::now();
    // the sound, measured for its loudness on its own thread while the first pictures are made
    let sound = match Format::of_export(&s).filter(|_| s.audio.is_some()) {
        Some(f) => SoundOut::unmeasured(r.seq(), (start, end), f, Target::of_export(&s))
            .map_err(before)?
            .map(|o| Box::new(o) as Box<dyn Sound>),
        None => None,
    };
    // captions in the file
    let cues = if s.subtitles.embed && s.container.subtitle_codec().is_some() {
        crate::subtitles::cues(&seq, (start, end))
    } else {
        Vec::new()
    };
    let sound_first = secs(started_at);
    let t0 = std::time::Instant::now();
    let mut w = Writer::open(&s, s.size_for(seq.size), fps, &target, 2.0, sound, cues).map_err(before)?;
    // a sound track for each language, each its own mix (the sequence playing that language)
    if let (Some((own, more)), Some(f)) = (languages, Format::of_export(&s).filter(|_| s.audio.is_some())) {
        let base = r.seq();
        let mut extra = Vec::new();
        for (code, name, iso) in more {
            let mut other = base.seq.clone();
            other.language = code;
            let view = crate::sequence::SeqRef { seq: &other, ..base };
            if let Some(o) = SoundOut::unmeasured(view, (start, end), f, Target::of_export(&s)).map_err(before)? {
                extra.push((Box::new(o) as Box<dyn Sound>, name, iso));
            }
        }
        w.add_languages(&s, own, extra).map_err(before)?;
    }
    w.set_chapters(&crate::exporter::chapters(&seq, (start, end), s.chapters));
    let open = secs(t0);
    let frames = if s.container.has_video() { (total_ms as f64 * fps_f / 1000.0).ceil() as u64 } else { 0 };
    // the export's frames: drawn into a float texture kept on the GPU
    let prior_fps = r.export_begin(fps_f, s.keeps_alpha()).map_err(|e| Failure { started: false, error: e })?;
    let result = (|| -> Result<(), Failure> {
        let cuts = cuts(&seq);
        let step = 1000.0 / fps_f;
        let mut started = false;
        let mut last_cut_key: Option<u64> = None;
        let mut draw = 0.0;
        for i in 0..frames {
            let t = start + at_ms(i, step);
            if t >= end {
                break;
            }
            let t0 = std::time::Instant::now();
            let frame = r.export_frame_index(start, i, fps);
            draw += secs(t0);
            // a keyframe where a cut falls since the last picture (not twice in half a second)
            let prev = if i == 0 { start } else { start + at_ms(i - 1, step) + 1 };
            let at_cut = i > 0 && cuts.iter().any(|c| (prev..=t).contains(c));
            let keyframe = at_cut && last_cut_key.is_none_or(|k| (i - k) as f64 >= fps_f / 2.0);
            if keyframe {
                last_cut_key = Some(i);
            }
            let fail = |e: String| if started { after(e) } else { before(e) };
            w.picture(&frame, i, keyframe).map_err(fail)?;
            started = true;
            let next_ms = at_ms(i + 1, step);
            w.ahead(next_ms).map_err(after)?;
            if !progress((next_ms as f32 / total_ms as f32).min(1.0)) {
                return Err(Failure { started: true, error: MediaError::Failed("stopped".into()) });
            }
        }
        let times = w.finish_timed().map_err(after)?;
        Times { sound_first, open, draw, ..times }.log(secs(started_at));
        Ok(())
    })();
    r.export_end(prior_fps);
    result
}

/// Sound for a [`Writer`]: interleaved pieces in order, in one format.
pub trait Sound: Send {
    fn format(&self) -> Format;
    /// Frames in all.
    fn frames(&self) -> u64;
    /// The next piece, at most `max_frames` long; `None` at the end.
    fn read(&mut self, max_frames: usize) -> Option<Vec<f32>>;
    /// Whatever has to be done before the first piece (measuring it for its loudness), called
    /// on the sound's thread while the first pictures are made.
    fn prepare(&mut self) {}
}

impl Sound for SoundOut {
    fn format(&self) -> Format {
        SoundOut::format(self)
    }

    fn frames(&self) -> u64 {
        SoundOut::frames(self)
    }

    fn read(&mut self, max_frames: usize) -> Option<Vec<f32>> {
        SoundOut::read(self, max_frames)
    }

    fn prepare(&mut self) {
        SoundOut::prepare(self)
    }
}

/// A WAV file's sound (32-bit float or integer samples), read as it's written out.
pub struct WavSound {
    reader: hound::WavReader<std::io::BufReader<std::fs::File>>,
    format: Format,
    frames: u64,
}

impl WavSound {
    pub fn open(path: &Path) -> Result<WavSound, MediaError> {
        let reader =
            hound::WavReader::open(path).map_err(|e| MediaError::Failed(format!("{}: {e}", path.display())))?;
        let spec = reader.spec();
        let format = Format { rate: spec.sample_rate, channels: spec.channels.clamp(1, 2) };
        let frames = reader.duration() as u64;
        Ok(WavSound { reader, format, frames })
    }
}

impl Sound for WavSound {
    fn format(&self) -> Format {
        self.format
    }

    fn frames(&self) -> u64 {
        self.frames
    }

    fn read(&mut self, max_frames: usize) -> Option<Vec<f32>> {
        let n = max_frames.max(1) * self.format.channels as usize;
        let spec = self.reader.spec();
        let out: Vec<f32> = match spec.sample_format {
            hound::SampleFormat::Float => self.reader.samples::<f32>().take(n).filter_map(Result::ok).collect(),
            hound::SampleFormat::Int => {
                let k = 1.0 / (1u64 << (spec.bits_per_sample.max(1) - 1)) as f32;
                self.reader.samples::<i32>().take(n).filter_map(Result::ok).map(|v| v as f32 * k).collect()
            }
        };
        (!out.is_empty()).then_some(out)
    }
}

/// An export's file being written from frames on the GPU (and its sound, its captions): what
/// [`export`] writes with, and what proxies and reversed clips are made with.
pub struct Writer {
    job: Job,
    sound_frames: u64,
}

impl Writer {
    /// A file at `target` made as `s` says (its container, codecs, rate, alpha, depth), of
    /// `size` at `fps`, a keyframe at least every `keyframe_s` seconds; `sound` its sound (in
    /// the format [`Format::of_export`] says), `cues` its captions (times from its start).
    pub fn open(
        s: &ExportSettings,
        size: (u32, u32),
        fps: (u32, u32),
        target: &Path,
        keyframe_s: f32,
        sound: Option<Box<dyn Sound>>,
        cues: Vec<crate::subtitles::Cue>,
    ) -> Result<Writer, String> {
        Writer::open_as(s, size, fps, target, keyframe_s, sound, cues, false)
    }

    /// [`Writer::open`] for a working copy (a proxy): made for speed where the encoder has a
    /// choice (Windows: the GPU maker's encoder without look-ahead, on a quicker preset).
    pub fn open_quick(
        s: &ExportSettings,
        size: (u32, u32),
        fps: (u32, u32),
        target: &Path,
        keyframe_s: f32,
    ) -> Result<Writer, String> {
        Writer::open_as(s, size, fps, target, keyframe_s, None, Vec::new(), true)
    }

    #[allow(clippy::too_many_arguments)]
    fn open_as(
        s: &ExportSettings,
        size: (u32, u32),
        fps: (u32, u32),
        target: &Path,
        keyframe_s: f32,
        sound: Option<Box<dyn Sound>>,
        cues: Vec<crate::subtitles::Cue>,
        #[cfg_attr(not(windows), allow(unused_variables))] quick: bool,
    ) -> Result<Writer, String> {
        supported(s)?;
        let s = s.migrated();
        let gpu = crate::compose::shared_gpu()?;
        let fps_f = fps.0 as f64 / fps.1.max(1) as f64;
        let target = target.to_path_buf();
        if let Some(d) = target.parent() {
            std::fs::create_dir_all(d).map_err(|e| e.to_string())?;
        }
        let alpha = s.keeps_alpha();
        let container = s.container;
        let format = sound.as_ref().map(|o| o.format());
        let (rate, channels) = format.map_or((48_000, 2), |f| (f.rate, f.channels as u32));
        let audio = match (format, s.audio.filter(|_| container.has_audio())) {
            (Some(format), Some(codec)) => Some(audio_out(&s, codec, format, &target)?),
            _ => None,
        };
        let sound = sound.filter(|_| audio.is_some());
        let audio_fmt = audio.as_ref().and_then(|a| audio_format(a, rate));
        let cues: Vec<Cue> = cues
            .into_iter()
            .map(|c| Cue { start_ns: c.start_ms as i64 * 1_000_000, end_ns: c.end_ms as i64 * 1_000_000, text: c.text })
            .collect();
        let has_video = container.has_video();
        let muxer = container_of(container).map(|c| {
            let fast = matches!(c, Box_::Mp4 | Box_::Mov | Box_::M4a);
            Arc::new(Mutex::new(Muxer {
                path: target.clone(),
                container: c,
                options: RecorderOptions {
                    fragment_ms: 4000,
                    sync_fragments: false,
                    fast_start: fast,
                    ..RecorderOptions::default()
                },
                video: has_video,
                audio: audio_fmt.clone(),
                audio_label: None,
                extras: Vec::new(),
                waiting_extra: Vec::new(),
                subtitles: (!cues.is_empty()).then(|| match container {
                    Container::WebM => SubtitleFormat::web_vtt(),
                    _ => SubtitleFormat::text(),
                }),
                recorder: None,
                waiting_audio: Vec::new(),
                waiting_cues: Vec::new(),
                alpha: None,
                error: None,
                pictures: 0,
                held: Default::default(),
                held_bytes: 0,
                audio_at: i64::MIN,
                audio_ended: false,
                chapters: Vec::new(),
            }))
        });
        // (a GIF's palette is made from its first frames)
        let frames = u64::MAX;
        let ten = s.ten_bit;
        // the encoder, and how its pictures are coded
        let mut coding = Coding::ycbcr(EXPORT_COLOR, 8, 8, (2, 2));
        // Windows: the GPU's own encoder for H.264, HEVC and AV1 (AV1 in software when the GPU
        // has no AV1 encoder; H.264 and HEVC need the GPU's)
        #[allow(unused_mut)]
        let mut gpu_video: Option<(VideoOut, Coding)> = None;
        #[cfg(windows)]
        if has_video && matches!(s.video, VideoCodec::H264 | VideoCodec::Hevc | VideoCodec::Av1) {
            let codec = match s.video {
                VideoCodec::H264 => VCodec::H264,
                VideoCodec::Hevc => VCodec::Hevc { main10: ten },
                _ => VCodec::Av1,
            };
            let ten = ten && codec != VCodec::H264;
            let opened = win::Input::for_device(&gpu, ten)
                .ok_or_else(|| "the graphics device can't draw 10-bit pictures for the encoder".to_string())
                .and_then(|input| {
                    let mut v = video_settings(codec, &s, size, fps, input.encoder_input());
                    v.keyframe_interval_s = keyframe_s;
                    v.quality = gpu_quality_of(codec, s.rate);
                    let m = muxer.as_ref().expect("a video container");
                    let hw = win::Hardware::open(&gpu.device, v, input, quick, sink_into(m))?;
                    Ok((VideoOut::Hardware(hw), input.coding(EXPORT_COLOR)))
                });
            match opened {
                Ok(v) => gpu_video = Some(v),
                Err(e) if codec == VCodec::Av1 => {
                    tracing::info!(error = %e, "no GPU AV1 encoder for the export; SVT-AV1 makes it");
                }
                Err(e) => return Err(e),
            }
        }
        let video = if !has_video {
            None
        } else if let Some((out, c)) = gpu_video {
            coding = c;
            Some(out)
        } else {
            let d = &gpu.device;
            use wgpu::TextureFormat as F;
            let (w, h) = size;
            let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
            Some(match s.video {
                #[cfg(target_os = "macos")]
                VideoCodec::H264 | VideoCodec::Hevc | VideoCodec::ProRes => {
                    let (codec, input, alpha_mode) = match s.video {
                        VideoCodec::H264 => (VCodec::H264, InputFormat::Nv12, None),
                        VideoCodec::Hevc if alpha => {
                            (VCodec::Hevc { main10: false }, InputFormat::Bgra, Some(AlphaMode::Premultiplied))
                        }
                        VideoCodec::Hevc if ten => (VCodec::Hevc { main10: true }, InputFormat::P010, None),
                        VideoCodec::Hevc => (VCodec::Hevc { main10: false }, InputFormat::Nv12, None),
                        _ => {
                            let p = match s.profile.min(4) {
                                0 => lightair_encode::ProRes::Proxy,
                                1 => lightair_encode::ProRes::Lt,
                                2 => lightair_encode::ProRes::Standard,
                                3 => lightair_encode::ProRes::Hq,
                                _ => lightair_encode::ProRes::P4444,
                            };
                            let input = if p.is_444() { InputFormat::Ayuv16 } else { InputFormat::P210 };
                            (VCodec::ProRes(p), input, (alpha && p.is_444()).then_some(AlphaMode::Straight))
                        }
                    };
                    let mut v = video_settings(codec, &s, size, fps, input);
                    v.keyframe_interval_s = keyframe_s;
                    v.alpha = alpha_mode;
                    if alpha_mode.is_some() && matches!(codec, VCodec::Hevc { .. }) {
                        v.alpha_quality = Some(0.75);
                    }
                    let (passes, c) = passes_of(input);
                    coding = c;
                    if alpha_mode.is_some() {
                        coding = coding.with_alpha(alpha_mode == Some(AlphaMode::Straight));
                    }
                    let m = muxer.as_ref().expect("a video container");
                    let (feed, ready, feeder) = start_feeder(gpu.device.clone(), v, m.clone())?;
                    VideoOut::Toolbox {
                        encoder: None,
                        ready: Some(ready),
                        planes: vt_planes::Cache::new(),
                        passes,
                        feed: Some(feed),
                        feeder: Some(feeder),
                    }
                }
                VideoCodec::Vp9 => {
                    let ten = ten && !alpha;
                    let input = if ten { InputFormat::P010 } else { InputFormat::Nv12 };
                    let mut v = video_settings(VCodec::Vp9, &s, size, fps, input);
                    v.alpha = alpha.then_some(AlphaMode::Straight);
                    v.keyframe_interval_s = keyframe_s.max(5.0);
                    let m = muxer.as_ref().expect("a video container");
                    let alpha_sink: Option<lightair_encode::software::vp9::AlphaSink> = alpha.then(|| {
                        let m = m.clone();
                        Box::new(move |pts: i64, a: Vec<u8>| lock(&m).alpha = Some((pts, a)))
                            as lightair_encode::software::vp9::AlphaSink
                    });
                    let options = lightair_encode::software::vp9::Options {
                        cpu_used: 4,
                        ..lightair_encode::software::vp9::Options::default()
                    };
                    let encoder = lightair_encode::software::vp9::Encoder::new(v, options, sink_into(m), alpha_sink)
                        .map_err(|e| e.to_string())?;
                    coding = if ten {
                        Coding::ycbcr(EXPORT_COLOR, 10, 16, (2, 2))
                    } else {
                        Coding::ycbcr(EXPORT_COLOR, 8, 8, (2, 2))
                    };
                    let mut planes = if ten {
                        vec![(Pass::Luma, F::R16Uint, (w, h)), (Pass::Chroma, F::Rg16Uint, (cw, ch))]
                    } else {
                        vec![(Pass::Luma, F::R8Uint, (w, h)), (Pass::Chroma, F::Rg8Uint, (cw, ch))]
                    };
                    if alpha {
                        coding = coding.with_alpha(true);
                        coding.alpha_max = 255;
                        planes.push((Pass::Alpha, F::R8Uint, (w, h)));
                    }
                    VideoOut::Vp9 { encoder, read: Readback::new(d, &planes), alpha, ten_bit: ten }
                }
                VideoCodec::Av1 => {
                    let input = if ten { InputFormat::P010 } else { InputFormat::Nv12 };
                    let mut v = video_settings(VCodec::Av1, &s, size, fps, input);
                    v.keyframe_interval_s = keyframe_s.max(5.0);
                    let m = muxer.as_ref().expect("a video container");
                    let options = lightair_encode::software::av1::Options {
                        speed: AV1_SPEED,
                        ..lightair_encode::software::av1::Options::default()
                    };
                    let encoder = lightair_encode::software::av1::Encoder::new(v, options, sink_into(m))
                        .map_err(|e| e.to_string())?;
                    coding = if ten {
                        Coding::ycbcr(EXPORT_COLOR, 10, 16, (2, 2))
                    } else {
                        Coding::ycbcr(EXPORT_COLOR, 8, 8, (2, 2))
                    };
                    let planes = if ten {
                        vec![(Pass::Luma, F::R16Uint, (w, h)), (Pass::Chroma, F::Rg16Uint, (cw, ch))]
                    } else {
                        vec![(Pass::Luma, F::R8Uint, (w, h)), (Pass::Chroma, F::Rg8Uint, (cw, ch))]
                    };
                    VideoOut::Av1 { encoder, read: Readback::new(d, &planes), ten_bit: ten }
                }
                VideoCodec::Ffv1 => {
                    let mut o = lightair_encode::software::ffv1::Options::rgba(w, h, 10);
                    o.alpha = alpha;
                    // the length is known from the sound when there is one (a hundred otherwise)
                    if let Some(snd) = sound.as_ref() {
                        let secs = snd.frames() as f64 / rate.max(1) as f64;
                        o.frames = (secs * fps_f).ceil().clamp(0.0, u32::MAX as f64) as u32;
                    }
                    coding = Coding::rgba(10, alpha, true);
                    coding.alpha_max = 1023;
                    let read = Readback::new(d, &[(Pass::RgbaUint, F::Rgba16Uint, (w, h))]);
                    VideoOut::Ffv1 { encoder: None, opts: o, held: Vec::new(), read, alpha }
                }
                VideoCodec::Gif => {
                    coding = Coding::rgba(8, false, true);
                    let mut opts = lightair_encode::stills::gif::GifOptions::new(w as u16, h as u16);
                    // error diffusion measured 3 to 8 dB closer to the frames than the ordered pattern
                    // (and no worse in size); a palette from the first frames (quicker, as good)
                    opts.dither = lightair_encode::stills::gif::Dither::Diffusion;
                    opts.sample_factor = 20;
                    VideoOut::Gif {
                        writer: None,
                        read: Readback::new(d, &[(Pass::RgbaUnorm, F::Rgba8Unorm, (w, h))]),
                        held: Vec::new(),
                        path: target.clone(),
                        opts,
                        delay_ns: (1e9 / fps_f) as i64,
                        total: frames,
                    }
                }
                VideoCodec::Png => {
                    let dir = target.parent().map(Path::to_path_buf).unwrap_or_default();
                    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
                    let prefix = target
                        .file_name()
                        .map(|n| n.to_string_lossy().replace("%05d.png", ""))
                        .unwrap_or_else(|| "frame_".into());
                    let wide = ten;
                    coding = Coding::rgba(if wide { 16 } else { 8 }, alpha, true);
                    let format = if wide { F::Rgba16Uint } else { F::Rgba8Unorm };
                    VideoOut::Png {
                        frames: lightair_encode::stills::png::PngSequence::new(dir, prefix, 0, 5, alpha),
                        read: Readback::new(
                            d,
                            &[(if wide { Pass::RgbaUint } else { Pass::RgbaUnorm }, format, (w, h))],
                        ),
                        wide,
                    }
                }
                v => return Err(format!("{} isn't exported natively here", v.name())),
            })
        };
        let border = if alpha { [0.0; 4] } else { [0.0, 0.0, 0.0, 1.0] };
        let sound_frames = sound.as_ref().map_or(0, |s| s.frames());
        let voice = match audio {
            Some(audio) => Some(VoiceThread::start(Voice {
                track: 0,
                audio: Some(audio),
                sound,
                sounded: 0,
                rate,
                channels,
                muxer: muxer.clone(),
            })?),
            None => None,
        };
        let job = Job {
            gpu: Gpu { converter: Converter::new(&gpu.device), device: gpu.device, queue: gpu.queue },
            size,
            fps,
            coding,
            video,
            voice,
            extra_voices: Vec::new(),
            rate,
            muxer,
            cues,
            border,
            times: Times::default(),
        };
        Ok(Writer { job, sound_frames })
    }

    /// Encodes `frame` (premultiplied R'G'B'A, any size: fitted in the picture) as picture `i`;
    /// a keyframe when `keyframe`.
    pub fn picture(&mut self, frame: &wgpu::Texture, i: u64, keyframe: bool) -> Result<(), String> {
        let pts = self.job.frame_ns(i);
        self.picture_at(frame, pts, keyframe)
    }

    /// [`Writer::picture`] shown at `pts_ns` from the start (a variable rate kept).
    pub fn picture_at(&mut self, frame: &wgpu::Texture, pts_ns: i64, keyframe: bool) -> Result<(), String> {
        self.job.picture(frame, pts_ns, keyframe)?;
        self.job.check()
    }

    /// Before the first picture: the file's own sound named and tagged (`own`: name, ISO 639-2
    /// language), and a further sound track for each of `more` (its sound, name, language), each
    /// encoded as the file's own sound is. Only a file that holds several sound tracks (MP4,
    /// MOV, MKV) takes them.
    pub fn add_languages(
        &mut self,
        s: &ExportSettings,
        own: (String, String),
        more: Vec<(Box<dyn Sound>, String, String)>,
    ) -> Result<(), String> {
        if !matches!(s.container, Container::Mp4 | Container::Mov | Container::Mkv) {
            return Err(format!("{} holds one sound track", s.container.name()));
        }
        let Some(codec) = s.audio else { return Err("the export has no sound".into()) };
        let Some(m) = self.job.muxer.clone() else { return Err("no file".into()) };
        if lock(&m).recorder.is_some() {
            return Err("the file is already open".into());
        }
        lock(&m).audio_label = Some(own);
        let s = s.migrated();
        for (sound, name, language) in more {
            let format = sound.format();
            let audio = audio_out(&s, codec, format, &lock(&m).path.clone())?;
            let fmt = audio_format(&audio, format.rate).ok_or("that sound can't be a track of its own")?;
            let k = {
                let mut g = lock(&m);
                g.extras.push((fmt, name, language));
                g.extras.len()
            };
            self.job.extra_voices.push(VoiceThread::start(Voice {
                track: k,
                audio: Some(audio),
                sound: Some(sound),
                sounded: 0,
                rate: format.rate,
                channels: format.channels as u32,
                muxer: Some(m.clone()),
            })?);
        }
        Ok(())
    }

    /// The sound up to a second past `ms` (from the start), and the captions that start by then.
    pub fn ahead(&mut self, ms: u64) -> Result<(), String> {
        let want = (ms * self.job.rate as u64 / 1000 + self.job.rate as u64).min(self.sound_frames);
        if let Some(v) = &self.job.voice {
            v.allow(want, false);
        }
        for v in &self.job.extra_voices {
            v.allow(want, false);
        }
        self.job.cues_to(Some(ms as i64 * 1_000_000))
    }

    /// The rest of the sound, what the encoders hold, and the file's index: it's complete.
    pub fn finish(self) -> Result<(), String> {
        self.finish_timed().map(|_| ())
    }

    /// [`Writer::finish`], and where the time went.
    /// The file's chapters, (ms from its start, name): before its first picture (MP4, MOV,
    /// MKV and WebM; other formats have none).
    pub fn set_chapters(&mut self, chapters: &[(u64, String)]) {
        if let Some(m) = &self.job.muxer {
            lock(m).chapters = chapters.iter().map(|(ms, n)| (*ms as i64 * 1_000_000, n.clone())).collect();
        }
    }

    pub fn finish_timed(self) -> Result<Times, String> {
        if let Some(v) = &self.job.voice {
            v.allow(self.sound_frames, true);
        }
        for v in &self.job.extra_voices {
            v.allow(u64::MAX, true);
        }
        self.job.finish()
    }
}

/// SVT-AV1's preset for exports (0 slowest to 13 fastest): 8, over 100 frames a second at 1080p
/// on an M4 Pro.
pub const AV1_SPEED: u8 = 8;
