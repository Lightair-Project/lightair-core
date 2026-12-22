//! What an export makes: its container, its video and sound and how they're encoded, its size,
//! rate and stretch of time; ready-made settings for where it's going (`PRESETS`). Lightair's own
//! encoders make it (`export_sink`).
//!
//! DNxHR and MP3 exports are gone (the owner's decisions D3 and D5): settings saved with
//! them read as ProRes 422 HQ and AAC in M4A ([`ExportSettings::migrated`]).

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// The file an export is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Container {
    Mp4,
    Mov,
    Mkv,
    WebM,
    Gif,
    /// A folder of numbered PNG frames.
    Png,
    Wav,
    M4a,
    /// No longer made: read from settings saved before, as M4A ([`ExportSettings::migrated`]).
    #[doc(hidden)]
    Mp3,
    Flac,
}

impl Container {
    pub const ALL: [Container; 9] = [
        Container::Mp4,
        Container::Mov,
        Container::Mkv,
        Container::WebM,
        Container::Gif,
        Container::Png,
        Container::Wav,
        Container::M4a,
        Container::Flac,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Container::Mp4 => "MP4",
            Container::Mov => "QuickTime (MOV)",
            Container::Mkv => "Matroska (MKV)",
            Container::WebM => "WebM",
            Container::Gif => "GIF",
            Container::Png => "PNG frames",
            Container::Wav => "WAV",
            Container::M4a => "M4A",
            Container::Mp3 => "MP3",
            Container::Flac => "FLAC",
        }
    }

    pub fn ext(self) -> &'static str {
        match self {
            Container::Mp4 => "mp4",
            Container::Mov => "mov",
            Container::Mkv => "mkv",
            Container::WebM => "webm",
            Container::Gif => "gif",
            Container::Png => "png",
            Container::Wav => "wav",
            Container::M4a => "m4a",
            Container::Mp3 => "mp3",
            Container::Flac => "flac",
        }
    }

    /// The codec a subtitle track takes in it (`None`: it carries none).
    pub fn subtitle_codec(self) -> Option<&'static str> {
        match self {
            Container::Mp4 | Container::Mov => Some("mov_text"),
            Container::Mkv => Some("srt"),
            Container::WebM => Some("webvtt"),
            _ => None,
        }
    }

    pub fn has_video(self) -> bool {
        !matches!(self, Container::Wav | Container::M4a | Container::Mp3 | Container::Flac)
    }

    pub fn has_audio(self) -> bool {
        !matches!(self, Container::Gif | Container::Png)
    }

    /// The video codecs it holds, the usual one first.
    pub fn video_codecs(self) -> &'static [VideoCodec] {
        use VideoCodec::*;
        match self {
            Container::Mp4 => &[H264, Hevc, Av1],
            Container::Mov => &[ProRes, H264, Hevc],
            Container::Mkv => &[H264, Hevc, Av1, Vp9, Ffv1],
            Container::WebM => &[Vp9, Av1],
            Container::Gif => &[Gif],
            Container::Png => &[Png],
            _ => &[],
        }
    }

    /// The audio codecs it holds, the usual one first.
    pub fn audio_codecs(self) -> &'static [AudioCodec] {
        use AudioCodec::*;
        match self {
            Container::Mp4 => &[Aac, Alac],
            Container::Mov => &[Aac, Pcm16, Pcm24, Alac],
            Container::Mkv => &[Aac, Opus, Flac, Pcm24],
            Container::WebM => &[Opus],
            Container::Wav => &[Pcm16, Pcm24],
            Container::M4a => &[Aac, Alac],
            Container::Mp3 => &[Aac],
            Container::Flac => &[Flac],
            _ => &[],
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum VideoCodec {
    H264,
    Hevc,
    /// ProRes: `profile` 0 Proxy, 1 LT, 2 422, 3 HQ, 4 4444.
    ProRes,
    /// No longer made: read from settings saved before, as ProRes 422 HQ
    /// ([`ExportSettings::migrated`]).
    #[doc(hidden)]
    DnxHr,
    Av1,
    Vp9,
    /// Lossless.
    Ffv1,
    Gif,
    Png,
}

impl VideoCodec {
    pub fn name(self) -> &'static str {
        match self {
            VideoCodec::H264 => "H.264",
            VideoCodec::Hevc => "HEVC (H.265)",
            VideoCodec::ProRes => "Apple ProRes",
            VideoCodec::DnxHr => "Avid DNxHR",
            VideoCodec::Av1 => "AV1",
            VideoCodec::Vp9 => "VP9",
            VideoCodec::Ffv1 => "FFV1 (lossless)",
            VideoCodec::Gif => "GIF",
            VideoCodec::Png => "PNG",
        }
    }

    /// Its profiles, if it has a choice of them.
    pub fn profiles(self) -> &'static [&'static str] {
        match self {
            VideoCodec::ProRes => &["Proxy", "LT", "422", "HQ", "4444"],
            VideoCodec::DnxHr => &["LB", "SQ", "HQ", "HQX"],
            _ => &[],
        }
    }

    /// Whether its size is set by quality or bitrate (the others have a fixed rate, or none).
    pub fn rate_controlled(self) -> bool {
        matches!(self, VideoCodec::H264 | VideoCodec::Hevc | VideoCodec::Av1 | VideoCodec::Vp9)
    }

    /// Whether a hardware encoder can make it (this computer's: Apple's, NVIDIA's, AMD's, Intel's).
    pub fn hardware_possible(self) -> bool {
        matches!(self, VideoCodec::H264 | VideoCodec::Hevc | VideoCodec::ProRes)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AudioCodec {
    Aac,
    /// 16-bit PCM (uncompressed).
    Pcm16,
    /// 24-bit PCM (uncompressed).
    Pcm24,
    Alac,
    Flac,
    /// No longer made: read from settings saved before, as AAC ([`ExportSettings::migrated`]).
    #[doc(hidden)]
    Mp3,
    Opus,
}

impl AudioCodec {
    /// Whether it throws detail away (and can raise peaks as it does).
    pub fn lossy(self) -> bool {
        matches!(self, AudioCodec::Aac | AudioCodec::Mp3 | AudioCodec::Opus)
    }

    pub fn name(self) -> &'static str {
        match self {
            AudioCodec::Aac => "AAC",
            AudioCodec::Pcm16 => "PCM 16-bit",
            AudioCodec::Pcm24 => "PCM 24-bit",
            AudioCodec::Alac => "Apple Lossless",
            AudioCodec::Flac => "FLAC",
            AudioCodec::Mp3 => "MP3",
            AudioCodec::Opus => "Opus",
        }
    }

    /// Whether a bitrate is chosen (the lossless and uncompressed ones take what they need).
    pub fn has_bitrate(self) -> bool {
        matches!(self, AudioCodec::Aac | AudioCodec::Mp3 | AudioCodec::Opus)
    }
}

/// How big the video comes out: by quality (0 smallest to 100 best), or a bitrate (kbps).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Rate {
    Quality(u8),
    Bitrate(u32),
}

/// Everything an export is made with.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(remote = "Self")]
pub struct ExportSettings {
    pub container: Container,
    pub video: VideoCodec,
    /// The codec's profile (`VideoCodec::profiles`).
    pub profile: u8,
    /// A hardware encoder when there is one.
    pub hardware: bool,
    pub rate: Rate,
    /// 10 bits a colour (HEVC, AV1, ProRes and DNxHR HQX are 10-bit where they can be).
    pub ten_bit: bool,
    /// The frame size; `None`: the project's.
    pub size: Option<(u32, u32)>,
    /// Frames a second; `None`: the project's.
    pub fps: Option<f64>,
    /// The sound; `None`: none.
    pub audio: Option<AudioCodec>,
    pub audio_kbps: u32,
    pub sample_rate: u32,
    pub channels: u8,
    /// Keeps transparency: where nothing covers the frame, it's see-through (formats that can
    /// carry it: `ExportSettings::alpha_possible`).
    #[serde(default)]
    pub alpha: bool,
    /// The sound brought to a loudness (measured first, then turned up or down, its peaks held
    /// under −1 dBTP); off: as it's mixed.
    #[serde(default, skip_serializing_if = "crate::loudness::LoudnessTarget::is_off")]
    pub loudness: crate::loudness::LoudnessTarget,
    /// The canvas's captions as subtitles: in the file, beside it, or neither.
    #[serde(default, skip_serializing_if = "crate::subtitles::SubtitleOut::is_off")]
    pub subtitles: crate::subtitles::SubtitleOut,
    /// The timeline's markers as the file's chapters (MP4, MOV, MKV and WebM).
    #[serde(default)]
    pub chapters: ChapterMode,
}

/// Whether the timeline's markers become the export's chapters ([`chapters`] says which).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChapterMode {
    Off,
    #[default]
    On,
}

/// The chapter colour (the markers' purple).
pub const CHAPTER_COLOUR: u32 = 0xA78BFA;

/// Whether a marker is picked as a chapter: purple, or named "Chapter…".
pub fn is_chapter_marker(m: &crate::sequence::Marker) -> bool {
    m.colour == Some(CHAPTER_COLOUR) || m.name.trim_start().to_lowercase().starts_with("chapter")
}

/// The chapters an export of `range` (sequence ms) gets: (ms from its start, name), in time order.
/// The chapter markers ([`is_chapter_marker`]) when there are any in it, else every marker. The
/// first starts at 0 ("Start" when no marker is there); an unnamed marker is "Chapter n".
pub fn chapters(seq: &crate::sequence::Sequence, (start, end): (u64, u64), mode: ChapterMode) -> Vec<(u64, String)> {
    if mode == ChapterMode::Off {
        return Vec::new();
    }
    let within: Vec<&crate::sequence::Marker> =
        seq.markers.iter().filter(|m| (start..end).contains(&m.at_ms)).collect();
    let marked = within.iter().any(|m| is_chapter_marker(m));
    let mut picked: Vec<&crate::sequence::Marker> =
        within.into_iter().filter(|m| !marked || is_chapter_marker(m)).collect();
    picked.sort_by_key(|m| m.at_ms);
    if picked.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    if picked[0].at_ms > start {
        out.push((0, "Start".to_string()));
    }
    for m in picked {
        let name = m.name.trim();
        let name = name.strip_prefix("Chapter:").map(str::trim).filter(|n| !n.is_empty()).unwrap_or(name);
        let name = if name.is_empty() { format!("Chapter {}", out.len() + 1) } else { name.to_string() };
        out.push((m.at_ms - start, name));
    }
    out
}

impl Serialize for ExportSettings {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        ExportSettings::serialize(self, s)
    }
}

/// Settings read are [`ExportSettings::migrated`]: DNxHR and MP3 from older projects come in as
/// ProRes 422 HQ and M4A.
impl<'de> Deserialize<'de> for ExportSettings {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        ExportSettings::deserialize(d).map(ExportSettings::migrated)
    }
}

/// The FFV1 encoder (the lossless archive) is ready to offer (the owner's decision D4).
pub const FFV1_READY: bool = true;

impl Default for ExportSettings {
    fn default() -> Self {
        PRESETS[0].2
    }
}

const fn video(
    container: Container,
    video: VideoCodec,
    rate: Rate,
    audio: Option<AudioCodec>,
    audio_kbps: u32,
) -> ExportSettings {
    ExportSettings {
        container,
        video,
        profile: 2,
        hardware: true,
        rate,
        ten_bit: false,
        size: None,
        fps: None,
        audio,
        audio_kbps,
        sample_rate: 48_000,
        channels: 2,
        alpha: false,
        loudness: crate::loudness::LoudnessTarget::Off,
        subtitles: crate::subtitles::SubtitleOut { embed: false, file: None },
        chapters: ChapterMode::On,
    }
}

/// Ready-made settings: (name, what it's for, the settings).
pub const PRESETS: &[(&str, &str, ExportSettings)] = &[
    (
        "Standard",
        "H.264 MP4: plays anywhere, uploads anywhere",
        video(Container::Mp4, VideoCodec::H264, Rate::Quality(70), Some(AudioCodec::Aac), 192),
    ),
    (
        "YouTube",
        "H.264, a high bitrate for YouTube's own encode, sound at −14 LUFS",
        ExportSettings {
            loudness: crate::loudness::LoudnessTarget::Streaming,
            ..video(Container::Mp4, VideoCodec::H264, Rate::Quality(85), Some(AudioCodec::Aac), 320)
        },
    ),
    (
        "Social (vertical)",
        "1080×1920 H.264 for Reels, TikTok and Shorts, sound at −14 LUFS",
        ExportSettings {
            size: Some((1080, 1920)),
            loudness: crate::loudness::LoudnessTarget::Streaming,
            ..video(Container::Mp4, VideoCodec::H264, Rate::Bitrate(12_000), Some(AudioCodec::Aac), 192)
        },
    ),
    (
        "Small file",
        "HEVC: half the size of H.264 for the same look",
        video(Container::Mp4, VideoCodec::Hevc, Rate::Quality(45), Some(AudioCodec::Aac), 128),
    ),
    (
        "ProRes 422 HQ",
        "For editing elsewhere (Final Cut, Premiere, Resolve)",
        ExportSettings {
            profile: 3,
            ten_bit: true,
            ..video(Container::Mov, VideoCodec::ProRes, Rate::Quality(100), Some(AudioCodec::Pcm24), 192)
        },
    ),
    (
        "AV1",
        "AV1 MP4: smaller than HEVC, for the web and YouTube (slow to make without a GPU that encodes it)",
        ExportSettings {
            hardware: false,
            ..video(Container::Mp4, VideoCodec::Av1, Rate::Quality(70), Some(AudioCodec::Aac), 192)
        },
    ),
    (
        "Web (WebM)",
        "VP9 and Opus, for the web",
        ExportSettings {
            hardware: false,
            ..video(Container::WebM, VideoCodec::Vp9, Rate::Quality(70), Some(AudioCodec::Opus), 160)
        },
    ),
    (
        "Archive (lossless)",
        "FFV1 and FLAC in MKV: every pixel, big",
        ExportSettings {
            hardware: false,
            ..video(Container::Mkv, VideoCodec::Ffv1, Rate::Quality(100), Some(AudioCodec::Flac), 192)
        },
    ),
    (
        "ProRes 4444 (transparent)",
        "Keeps transparency, for compositing in any editor",
        ExportSettings {
            profile: 4,
            ten_bit: true,
            alpha: true,
            hardware: false,
            ..video(Container::Mov, VideoCodec::ProRes, Rate::Quality(100), Some(AudioCodec::Pcm24), 192)
        },
    ),
    (
        "HEVC (transparent)",
        "Keeps transparency, small: Final Cut, Motion, Safari (Mac)",
        ExportSettings {
            alpha: true,
            ..video(Container::Mov, VideoCodec::Hevc, Rate::Quality(85), Some(AudioCodec::Aac), 192)
        },
    ),
    (
        "WebM (transparent)",
        "Keeps transparency, VP9: browsers and overlays",
        ExportSettings {
            alpha: true,
            hardware: false,
            ..video(Container::WebM, VideoCodec::Vp9, Rate::Quality(85), Some(AudioCodec::Opus), 160)
        },
    ),
    (
        "GIF",
        "Animated, 15 fps, at most 960 wide, no sound",
        ExportSettings {
            size: None,
            fps: Some(15.0),
            hardware: false,
            ..video(Container::Gif, VideoCodec::Gif, Rate::Quality(70), None, 192)
        },
    ),
    (
        "PNG frames",
        "Every frame as a PNG image, in a folder",
        ExportSettings { hardware: false, ..video(Container::Png, VideoCodec::Png, Rate::Quality(100), None, 192) },
    ),
    (
        "Audio (WAV)",
        "The sound alone, uncompressed, at −16 LUFS",
        ExportSettings {
            hardware: false,
            loudness: crate::loudness::LoudnessTarget::Podcast,
            ..video(Container::Wav, VideoCodec::H264, Rate::Quality(70), Some(AudioCodec::Pcm24), 192)
        },
    ),
    (
        "Audio (FLAC)",
        "The sound alone, lossless and smaller than WAV, at −16 LUFS",
        ExportSettings {
            hardware: false,
            loudness: crate::loudness::LoudnessTarget::Podcast,
            ..video(Container::Flac, VideoCodec::H264, Rate::Quality(70), Some(AudioCodec::Flac), 192)
        },
    ),
    (
        "Podcast",
        "The sound alone, AAC in M4A at −16 LUFS, for podcast apps",
        ExportSettings {
            hardware: false,
            loudness: crate::loudness::LoudnessTarget::Podcast,
            ..video(Container::M4a, VideoCodec::H264, Rate::Quality(70), Some(AudioCodec::Aac), 128)
        },
    ),
];

impl ExportSettings {
    /// Whether this container and codec can keep transparency (HEVC's: Apple's encoder only).
    pub fn alpha_possible(&self) -> bool {
        matches!(
            (self.container, self.video),
            (Container::Mov, VideoCodec::ProRes)
                | (Container::WebM | Container::Mkv, VideoCodec::Vp9)
                | (Container::Mkv, VideoCodec::Ffv1)
                | (Container::Png, VideoCodec::Png)
        ) || (cfg!(target_os = "macos") && (self.container, self.video) == (Container::Mov, VideoCodec::Hevc))
    }

    /// Whether this export keeps transparency.
    pub fn keeps_alpha(&self) -> bool {
        self.alpha && self.alpha_possible()
    }

    /// Settings saved before DNxHR and MP3 exports were dropped, made into what replaces them:
    /// DNxHR is ProRes 422 HQ, MP3 is AAC (an MP3 file an M4A).
    pub fn migrated(mut self) -> ExportSettings {
        if self.video == VideoCodec::DnxHr {
            self.video = VideoCodec::ProRes;
            self.profile = 3;
            self.ten_bit = true;
            self.hardware = true;
            if self.container != Container::Mkv {
                self.container = Container::Mov;
            }
        }
        if self.container == Container::Mp3 {
            self.container = Container::M4a;
        }
        if self.audio == Some(AudioCodec::Mp3) {
            self.audio = Some(AudioCodec::Aac);
        }
        self
    }

    /// Whether Lightair offers it (the lossless archive only once its encoder is ready; ProRes
    /// not on Windows, which has no ProRes encoder: decision D2).
    pub fn available(&self) -> bool {
        let video = self.container.has_video();
        !(video && self.video == VideoCodec::Ffv1 && !FFV1_READY)
            && !(video && self.video == VideoCodec::ProRes && cfg!(windows))
    }

    /// The settings made to fit together after one changed: a video codec and audio codec the
    /// container holds, a profile the codec has.
    pub fn fixed(self) -> ExportSettings {
        self.migrated().fix()
    }

    fn fix(mut self) -> ExportSettings {
        let vs = self.container.video_codecs();
        if !vs.is_empty() && !vs.contains(&self.video) {
            self.video = vs[0];
        }
        let n = self.video.profiles().len();
        if n > 0 && self.profile as usize >= n {
            self.profile = (n as u8).saturating_sub(1).min(2);
        }
        let aus = self.container.audio_codecs();
        match (self.container.has_audio(), self.audio) {
            (false, _) => self.audio = None,
            (true, Some(a)) if !aus.contains(&a) => self.audio = aus.first().copied(),
            (true, None) if !self.container.has_video() => self.audio = aus.first().copied(),
            _ => {}
        }
        if self.audio_kbps == 0 {
            self.audio_kbps = 192;
        }
        if self.alpha && !self.alpha_possible() {
            self.alpha = false;
        }
        // ProRes keeps transparency in 4444 only
        if self.alpha && self.video == VideoCodec::ProRes {
            self.profile = 4;
        }
        self
    }

    /// The frame size made from a project of `project` size.
    pub fn size_for(&self, project: (u32, u32)) -> (u32, u32) {
        let (w, h) = self.size.unwrap_or(project);
        match self.video {
            // a GIF at most 960 wide
            VideoCodec::Gif if w > 960 => (960, even(h as f64 * 960.0 / w as f64)),
            _ => (even(w as f64), even(h as f64)),
        }
    }

    /// Frames a second, from a project at `project`.
    pub fn fps_for(&self, project: f64) -> f64 {
        self.fps.unwrap_or(project).clamp(1.0, 240.0)
    }

    /// A rough size of the file (bytes) for `duration_ms`, when it can be known beforehand.
    pub fn estimate(&self, project: (u32, u32), project_fps: f64, duration_ms: u64) -> Option<u64> {
        let secs = duration_ms as f64 / 1000.0;
        let (w, h) = self.size_for(project);
        let fps = self.fps_for(project_fps);
        let pixels = w as f64 * h as f64 * fps;
        let video_kbps = if !self.container.has_video() {
            0.0
        } else {
            match (self.video, self.rate) {
                (v, Rate::Bitrate(k)) if v.rate_controlled() => k as f64,
                (VideoCodec::H264, Rate::Quality(q)) => pixels / 30_000.0 * quality_factor(q),
                (VideoCodec::Hevc | VideoCodec::Av1 | VideoCodec::Vp9, Rate::Quality(q)) => {
                    pixels / 55_000.0 * quality_factor(q)
                }
                // ProRes (Apple's rates at 1080p30, scaled by pixels)
                (VideoCodec::ProRes, _) => {
                    [45_000.0, 102_000.0, 147_000.0, 220_000.0, 330_000.0][self.profile.min(4) as usize] * pixels
                        / (1920.0 * 1080.0 * 30.0)
                }
                (VideoCodec::DnxHr, _) => {
                    [45_000.0, 145_000.0, 220_000.0, 220_000.0][self.profile.min(3) as usize] * pixels
                        / (1920.0 * 1080.0 * 30.0)
                }
                _ => return None,
            }
        };
        let audio_kbps = match self.audio {
            Some(a) if a.has_bitrate() => self.audio_kbps as f64,
            Some(AudioCodec::Pcm16) => self.sample_rate as f64 * 16.0 * self.channels as f64 / 1000.0,
            Some(AudioCodec::Pcm24) => self.sample_rate as f64 * 24.0 * self.channels as f64 / 1000.0,
            Some(_) => self.sample_rate as f64 * 12.0 * self.channels as f64 / 1000.0,
            None => 0.0,
        };
        Some(((video_kbps + audio_kbps) * 1000.0 / 8.0 * secs) as u64)
    }

    /// Where it's written for `out` (PNG frames: a folder named like it).
    pub fn target(&self, out: &Path) -> PathBuf {
        if self.container == Container::Png {
            let dir = out.with_extension("");
            let stem = dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "frame".into());
            dir.join(format!("{stem}_%05d.png"))
        } else {
            out.with_extension(self.container.ext())
        }
    }
}

/// How much more a quality asks for than "good enough" (quality 70).
fn quality_factor(q: u8) -> f64 {
    0.35 + (q.min(100) as f64 / 100.0).powf(2.2) * 2.0
}

fn even(v: f64) -> u32 {
    ((v.round() as u32).max(2)) & !1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn presets_fit_their_containers() {
        for (name, _, p) in PRESETS {
            if p.alpha && !p.alpha_possible() {
                // transparency this platform's encoder can't make (HEVC alpha off macOS): the
                // preset loses its alpha and nothing else
                assert_eq!(p.fixed(), ExportSettings { alpha: false, ..*p }, "{name}");
            } else {
                assert_eq!(p.fixed(), *p, "{name}");
            }
        }
    }

    #[test]
    fn a_container_change_fixes_the_codecs() {
        let s = ExportSettings { container: Container::WebM, ..ExportSettings::default() }.fixed();
        assert_eq!((s.video, s.audio), (VideoCodec::Vp9, Some(AudioCodec::Opus)));
        let s = ExportSettings { container: Container::Wav, ..ExportSettings::default() }.fixed();
        assert_eq!(s.audio, Some(AudioCodec::Pcm16));
        let s = ExportSettings { container: Container::Gif, ..ExportSettings::default() }.fixed();
        assert_eq!((s.video, s.audio), (VideoCodec::Gif, None));
    }

    #[test]
    fn sizes_fit_and_scale() {
        let s = ExportSettings { size: Some((1280, 720)), ..ExportSettings::default() };
        assert_eq!(s.size_for((1920, 1080)), (1280, 720));
        assert_eq!(ExportSettings::default().size_for((1920, 1080)), (1920, 1080), "no size chosen: no scaling");
        let gif = ExportSettings { container: Container::Gif, video: VideoCodec::Gif, ..ExportSettings::default() };
        assert_eq!(gif.size_for((1920, 1080)), (960, 540));
    }

    #[test]
    fn estimates_are_sensible() {
        let mb = |s: ExportSettings| s.estimate((1920, 1080), 30.0, 60_000).unwrap() as f64 / 1e6;
        let h264 = mb(ExportSettings::default());
        assert!((10.0..200.0).contains(&h264), "{h264}");
        let prores_preset = PRESETS.iter().find(|(_, _, p)| p.video == VideoCodec::ProRes).expect("a ProRes preset");
        let prores = mb(prores_preset.2);
        assert!(prores > h264 * 5.0, "{prores} vs {h264}");
        let fixed = mb(ExportSettings { rate: Rate::Bitrate(8_000), audio: None, ..ExportSettings::default() });
        assert!((fixed - 60.0).abs() < 1.0, "{fixed}");
    }
}
