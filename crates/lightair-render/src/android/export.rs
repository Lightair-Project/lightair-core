//! An export written on Android with nothing read back: each finished frame drawn into the
//! hardware encoder's input surface ([`super::EncoderSurface`]), H.264 or HEVC and AAC through
//! MediaCodec (lightair-encode's `android`), the file written by lightair-encode's own MP4 writer
//! (fast start, the sound's priming and length in its edit list). The caller renders the frames
//! (a [`crate::seqrender::SequenceRenderer`]'s `export_frame`) and mixes the sound.
//!
//! Where the GPU can't draw into the encoder's surface (OpenGL ES, no display timing), each frame
//! is converted to NV12 on the GPU instead ([`crate::to_yuv`]), read back, and written into the
//! encoder's input buffers.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use crate::to_yuv::{Coding, Converter, Pass, Place, Readback};
use lightair_encode::android::{AudioEncoder, VideoEncoder};
use lightair_encode::encoder::{AudioSettings, VideoOutput, VideoSettings};
use lightair_encode::{
    AudioEncode, AudioFormat, Color, Container, Finished, Packet, Recorder, RecorderOptions, TrackFormat, TrackSpec,
    VideoCodec, VideoEncode,
};

/// What to write.
#[derive(Debug, Clone)]
pub struct FileExportSettings {
    pub path: PathBuf,
    /// H.264 or HEVC.
    pub codec: VideoCodec,
    pub size: (u32, u32),
    /// Frames per second as a fraction.
    pub fps: (u32, u32),
    pub video_kbps: u32,
    /// The pictures' colour (the encoder converts to it and the file says it).
    pub color: Color,
    /// AAC's rate (48 kHz stereo); `None`: no sound track.
    pub audio_kbps: Option<u32>,
}

/// The file once the video's format is known (the encoder's first output); sound waits until then.
struct Mux {
    path: PathBuf,
    audio: Option<AudioFormat>,
    recorder: Option<Recorder>,
    waiting_audio: Vec<(Vec<u8>, i64)>,
    pictures: u64,
    error: Option<String>,
}

impl Mux {
    fn video(&mut self, out: VideoOutput) {
        if self.error.is_some() {
            return;
        }
        let r = (|| -> Result<(), lightair_encode::Error> {
            let p = match out {
                VideoOutput::Packet(p) => p,
                VideoOutput::Dropped { pts_ns } => {
                    tracing::warn!(pts_ns, "the encoder dropped a frame");
                    return Ok(());
                }
                VideoOutput::Failed(e) => return Err(e),
            };
            if self.recorder.is_none() {
                let Some(f) = p.format.as_deref().cloned() else {
                    return Err(lightair_encode::Error::Mux("the encoder gave no stream format".into()));
                };
                let mut tracks = vec![TrackSpec::new(TrackFormat::Video(f))];
                if let Some(a) = &self.audio {
                    tracks.push(TrackSpec::new(TrackFormat::Audio(a.clone())));
                }
                let options = RecorderOptions { sync_fragments: false, fast_start: true, ..Default::default() };
                let mut r = Recorder::create(&self.path, Container::Mp4, tracks, options)?;
                for (data, pts) in std::mem::take(&mut self.waiting_audio) {
                    r.write(1, Packet::audio(&data, pts))?;
                }
                self.recorder = Some(r);
            }
            self.pictures += 1;
            self.recorder.as_mut().expect("opened").write(0, p.packet())
        })();
        if let Err(e) = r {
            self.error = Some(e.to_string());
        }
    }

    fn audio(&mut self, data: Vec<u8>, pts_ns: i64) -> Result<(), String> {
        match &mut self.recorder {
            Some(r) => r.write(1, Packet::audio(&data, pts_ns)).map_err(|e| e.to_string()),
            None => {
                self.waiting_audio.push((data, pts_ns));
                Ok(())
            }
        }
    }
}

fn lock(m: &Mutex<Mux>) -> std::sync::MutexGuard<'_, Mux> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// How frames reach the encoder.
enum Frames {
    Surface(super::EncoderSurface),
    /// Converted to NV12 on the GPU and read back into its input buffers.
    Buffers {
        converter: Converter,
        coding: Coding,
        place: Place,
        readback: Readback,
    },
}

pub struct FileExport {
    frames: Frames,
    video: VideoEncoder,
    audio: Option<AudioEncoder>,
    mux: Arc<Mutex<Mux>>,
    /// Sound frames given so far.
    sound_frames: u64,
    frames_drawn: u64,
}

impl FileExport {
    /// Opens the encoders. Fails (before anything is written) when the phone has no encoder for
    /// the codec or size, or its GPU can't draw into the encoder's surface.
    pub fn new(s: &FileExportSettings) -> Result<FileExport, String> {
        let audio = match s.audio_kbps {
            Some(kbps) => Some(AudioEncoder::new(&AudioSettings::aac(kbps)).map_err(|e| e.to_string())?),
            None => None,
        };
        let mux = Arc::new(Mutex::new(Mux {
            path: s.path.clone(),
            audio: audio.as_ref().map(|a| a.format().clone()),
            recorder: None,
            waiting_audio: Vec::new(),
            pictures: 0,
            error: None,
        }));
        let settings = VideoSettings {
            fps_num: s.fps.0.max(1),
            fps_den: s.fps.1.max(1),
            keyframe_interval_s: 1.0,
            realtime: false,
            color: s.color,
            ..VideoSettings::streaming(s.codec, s.size.0, s.size.1, 30, s.video_kbps)
        };
        let sink = || -> lightair_encode::encoder::VideoSink {
            let mux = mux.clone();
            Box::new(move |out: VideoOutput| lock(&mux).video(out))
        };
        let video = VideoEncoder::new(settings.clone(), sink()).map_err(|e| e.to_string())?;
        let (video, frames) = match unsafe { super::EncoderSurface::new(video.window(), s.size) } {
            Some(surface) => (video, Frames::Surface(surface)),
            None => {
                drop(video);
                tracing::info!("the GPU can't draw into the encoder: frames converted and read back");
                let gpu = crate::compose::shared_gpu()?;
                let video = VideoEncoder::with_buffers(settings, sink()).map_err(|e| e.to_string())?;
                let (w, h) = s.size;
                let chroma = (w.div_ceil(2), h.div_ceil(2));
                let frames = Frames::Buffers {
                    converter: Converter::new(&gpu.device),
                    // rounded, not dithered (the encoder spends bits on a dither)
                    coding: Coding { dither: 0.0, ..Coding::ycbcr(s.color, 8, 8, (2, 2)) },
                    place: Place::fit(s.size, s.size),
                    readback: Readback::new(
                        &gpu.device,
                        &[
                            (Pass::Luma, wgpu::TextureFormat::R8Uint, (w, h)),
                            (Pass::Chroma, wgpu::TextureFormat::Rg8Uint, chroma),
                        ],
                    ),
                };
                (video, frames)
            }
        };
        Ok(FileExport { frames, video, audio, mux, sound_frames: 0, frames_drawn: 0 })
    }

    pub fn path(&self) -> PathBuf {
        lock(&self.mux).path.clone()
    }

    /// The frame shown at `pts_ns` (rising, from 0): premultiplied R′G′B′A of the export's size.
    pub fn frame(&mut self, frame: &wgpu::Texture, pts_ns: i64) -> Result<(), String> {
        if let Some(e) = lock(&self.mux).error.clone() {
            return Err(e);
        }
        match &mut self.frames {
            Frames::Surface(surface) => {
                if !surface.draw(frame, pts_ns) {
                    return Err("a frame couldn't be given to the encoder".into());
                }
            }
            Frames::Buffers { converter, coding, place, readback } => {
                let gpu = crate::compose::shared_gpu()?;
                let mut enc = gpu.device.create_command_encoder(&Default::default());
                converter.convert(
                    &gpu.queue,
                    &mut enc,
                    frame,
                    coding,
                    place,
                    [0.0, 0.0, 0.0, 1.0],
                    &readback.targets(),
                );
                readback.copy(&mut enc);
                gpu.queue.submit([enc.finish()]);
                let planes = readback.read(&gpu.device).ok_or("a frame couldn't be read back")?;
                let [y, uv] = &planes[..] else { return Err("a frame couldn't be read back".into()) };
                self.video
                    .encode_nv12(pts_ns, &y.data, y.width as usize, &uv.data, (uv.width * 2) as usize)
                    .map_err(|e| e.to_string())?;
            }
        }
        self.frames_drawn += 1;
        Ok(())
    }

    /// The next piece of sound, straight after the last: interleaved stereo f32 at 48 kHz.
    pub fn sound(&mut self, samples: &[f32]) -> Result<(), String> {
        let Some(a) = &mut self.audio else { return Ok(()) };
        let pts_ns = (self.sound_frames as i128 * 1_000_000_000 / 48_000) as i64;
        self.sound_frames += (samples.len() / 2) as u64;
        let packets = a.encode(samples, pts_ns).map_err(|e| e.to_string())?;
        let mut m = lock(&self.mux);
        for p in packets {
            m.audio(p.data, p.pts_ns)?;
        }
        Ok(())
    }

    /// Encodes what's left and finishes the file.
    pub fn finish(mut self) -> Result<Finished, String> {
        // every frame drawn reaches the muxer before this returns
        self.video.flush();
        if let Some(a) = &mut self.audio {
            let packets = a.flush().map_err(|e| e.to_string())?;
            let mut m = lock(&self.mux);
            for p in packets {
                m.audio(p.data, p.pts_ns)?;
            }
        }
        let mut m = lock(&self.mux);
        if let Some(e) = m.error.take() {
            return Err(e);
        }
        tracing::info!(drawn = self.frames_drawn, written = m.pictures, "export encoded");
        let mut r = m.recorder.take().ok_or("the encoder gave no pictures")?;
        if self.audio.is_some() {
            r.set_audio_length(1, self.sound_frames);
        }
        r.finish().map_err(|e| e.to_string())
    }
}
