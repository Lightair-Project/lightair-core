//! What the Editor's Media panel shows about a file beyond its size and length (docs/plans/
//! editor-media.md, E2-06 and E2-08): the exact frame rate, codec, start timecode and reel, read
//! once from the container; the clip's rating (kept in the project, not the file); and the proxy
//! a person asked for (its size and format). They're kept in the medium's `extra` map, so
//! projects and apps that don't know them carry them through unchanged.

use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::sequence::Media;
use crate::timecode::Rate;

/// What a probe read from a file.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Facts {
    /// Frame rate, exact (23.976 is 24000/1001); (0, 1) for stills and sound.
    pub rate: (u32, u32),
    /// "ProRes 422", "H.265 10-bit", "AAC" (the picture's, else the sound's).
    pub codec: String,
    /// The start timecode's frame count on the camera's clock, and its clock's rate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timecode: Option<TimecodeStart>,
    /// The reel: the timecode track's name, else the card folder's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reel: Option<String>,
    /// The file's creation time, as the container gives it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created: Option<String>,
    /// The container's own encoder or camera tag.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub camera: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct TimecodeStart {
    pub frame: u64,
    pub fps: f64,
    pub drop: bool,
}

impl Facts {
    /// The frame rate as people say it ("29.97"); `None` without one.
    pub fn rate_label(&self) -> Option<String> {
        (self.rate.0 > 0).then(|| Rate::new(self.rate.0, self.rate.1).label())
    }

    /// The start timecode as written, "10:02:14:08".
    pub fn timecode_label(&self) -> Option<String> {
        self.timecode.map(|t| Rate::of_fps(t.fps).timecode_of(t.frame, t.drop))
    }
}

/// Reads `path`'s facts (headers and the timecode track only: no pictures decoded).
pub fn read(path: &Path) -> Option<Facts> {
    use lightair_media::packet::{Codec, TrackKind};
    let info = lightair_media::probe(path).ok()?;
    let video = info.first(TrackKind::Video);
    let track = video.or_else(|| info.first(TrackKind::Audio))?;
    let mut codec = track.codec.name();
    let rate = video
        .and_then(|t| t.video.as_ref())
        .and_then(|v| v.frame_rate)
        .filter(|r| r.num > 0 && r.den > 0)
        .map(|r| Rate::of_fps(r.num as f64 / r.den as f64))
        .map_or((0, 1), |r| (r.num, r.den));
    if let Some(v) = video.and_then(|t| t.video.as_ref())
        && v.bit_depth > 8
        && !matches!(track.codec, Codec::ProRes(_))
    {
        codec = format!("{codec} {}-bit", v.bit_depth);
    }
    let timecode = crate::start_timecode::read(path).map(|t| TimecodeStart { frame: t.frame, fps: t.fps, drop: t.drop });
    let reel = info
        .tracks
        .iter()
        .find(|t| t.codec == Codec::Timecode)
        .and_then(|t| t.title.clone())
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            // card clips live in a folder named for the reel ("A001"): short, one word
            let folder = path.parent()?.file_name()?.to_string_lossy().into_owned();
            (folder.len() <= 12 && !folder.contains(' ') && folder.chars().any(|c| c.is_ascii_digit())).then_some(folder)
        });
    Some(Facts { rate, codec, timecode, reel, created: info.metadata.created.clone(), camera: info.metadata.encoder.clone() })
}

/// How small a proxy is (its short side, or a fraction of the original's).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProxySize {
    Quarter,
    Half,
    P720,
    P540,
}

impl ProxySize {
    pub const ALL: [ProxySize; 4] = [ProxySize::Quarter, ProxySize::Half, ProxySize::P720, ProxySize::P540];

    pub fn label(self) -> &'static str {
        match self {
            ProxySize::Quarter => "Quarter",
            ProxySize::Half => "Half",
            ProxySize::P720 => "720p",
            ProxySize::P540 => "540p",
        }
    }

    fn tag(self) -> &'static str {
        match self {
            ProxySize::Quarter => "quarter",
            ProxySize::Half => "half",
            ProxySize::P720 => "720",
            ProxySize::P540 => "540",
        }
    }

    /// The proxy's picture size for an original of `size` (even; never larger than it).
    pub fn of(self, size: (u32, u32)) -> (u32, u32) {
        let short = size.0.min(size.1).max(1) as f64;
        let k = match self {
            ProxySize::Quarter => 0.25,
            ProxySize::Half => 0.5,
            ProxySize::P720 => 720.0 / short,
            ProxySize::P540 => 540.0 / short,
        }
        .min(1.0);
        let even = |v: f64| ((v.round() as u32).max(2)) & !1;
        (even(size.0 as f64 * k), even(size.1 as f64 * k))
    }
}

/// What a proxy is encoded as.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProxyFormat {
    Hevc,
    H264,
    /// ProRes Proxy (macOS).
    ProRes,
}

impl ProxyFormat {
    /// The formats this computer makes.
    pub fn offered() -> Vec<ProxyFormat> {
        let mut v = vec![ProxyFormat::H264, ProxyFormat::Hevc];
        if cfg!(target_os = "macos") {
            v.insert(0, ProxyFormat::ProRes);
        }
        v
    }

    pub fn label(self) -> &'static str {
        match self {
            ProxyFormat::Hevc => "H.265",
            ProxyFormat::H264 => "H.264",
            ProxyFormat::ProRes => "ProRes Proxy",
        }
    }

    fn tag(self) -> &'static str {
        match self {
            ProxyFormat::Hevc => "hevc",
            ProxyFormat::H264 => "h264",
            ProxyFormat::ProRes => "prores",
        }
    }

    pub fn extension(self) -> &'static str {
        if self == ProxyFormat::ProRes { "mov" } else { "mp4" }
    }

    /// Roughly how many bytes a second of picture of `size` takes at `fps`.
    pub fn bytes_per_second(self, size: (u32, u32), fps: f64) -> f64 {
        let pixels = size.0 as f64 * size.1 as f64 * fps.max(1.0);
        match self {
            // about 4 Mb/s at 1080p30
            ProxyFormat::Hevc => (pixels / 15_000.0).clamp(1_500.0, 16_000.0) * 125.0,
            ProxyFormat::H264 => (pixels / 10_000.0).clamp(2_000.0, 24_000.0) * 125.0,
            // ProRes Proxy: about 45 Mb/s at 1080p30
            ProxyFormat::ProRes => pixels / (1920.0 * 1080.0 * 30.0) * 45_000.0 * 125.0,
        }
    }
}

/// The proxy asked for a medium.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProxyChoice {
    pub size: ProxySize,
    pub format: ProxyFormat,
}

impl ProxyChoice {
    /// What names its file.
    pub fn tag(self) -> String {
        format!("{}-{}", self.size.tag(), self.format.tag())
    }
}

impl Media {
    /// What its probe read (`None` until it's been read).
    pub fn facts(&self) -> Option<Facts> {
        serde_json::from_value(self.extra.get("facts")?.clone()).ok()
    }

    pub fn set_facts(&mut self, facts: &Facts) {
        if let Ok(v) = serde_json::to_value(facts) {
            self.extra.insert("facts".into(), v);
        }
    }

    /// Stars, 1 to 5.
    pub fn rating(&self) -> Option<u8> {
        self.extra.get("rating")?.as_u64().map(|r| r.min(5) as u8).filter(|r| *r > 0)
    }

    pub fn set_rating(&mut self, rating: Option<u8>) {
        match rating.filter(|r| *r > 0) {
            Some(r) => self.extra.insert("rating".into(), json!(r.min(5))),
            None => self.extra.remove("rating"),
        };
    }

    pub fn rejected(&self) -> bool {
        self.extra.get("rejected").and_then(Value::as_bool).unwrap_or(false)
    }

    pub fn set_rejected(&mut self, rejected: bool) {
        if rejected {
            self.extra.insert("rejected".into(), json!(true));
        } else {
            self.extra.remove("rejected");
        }
    }

    /// The proxy asked for it (Media › Proxies…); `None`: the automatic one above 1080p.
    pub fn proxy_choice(&self) -> Option<ProxyChoice> {
        serde_json::from_value(self.extra.get("proxy")?.clone()).ok()
    }

    pub fn set_proxy_choice(&mut self, choice: Option<ProxyChoice>) {
        match choice.and_then(|c| serde_json::to_value(c).ok()) {
            Some(v) => self.extra.insert("proxy".into(), v),
            None => self.extra.remove("proxy"),
        };
    }
}

/// How large the player's pictures are made while editing (E2-11): kept with the project.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlaybackQuality {
    /// Lowers itself while frames drop, and goes back up when there's room.
    Auto,
    #[default]
    Full,
    Half,
    Quarter,
}

impl PlaybackQuality {
    pub const ALL: [PlaybackQuality; 4] = [PlaybackQuality::Auto, PlaybackQuality::Full, PlaybackQuality::Half, PlaybackQuality::Quarter];

    pub fn label(self) -> &'static str {
        match self {
            PlaybackQuality::Auto => "Auto",
            PlaybackQuality::Full => "Full",
            PlaybackQuality::Half => "Half",
            PlaybackQuality::Quarter => "Quarter",
        }
    }

    /// The share of the full width and height (Auto starts at full).
    pub fn scale(self) -> f32 {
        match self {
            PlaybackQuality::Auto | PlaybackQuality::Full => 1.0,
            PlaybackQuality::Half => 0.5,
            PlaybackQuality::Quarter => 0.25,
        }
    }

    /// The next lower quality, if there is one (Auto's own steps: Full, Half, Quarter).
    pub fn lower(self) -> Option<PlaybackQuality> {
        match self {
            PlaybackQuality::Auto | PlaybackQuality::Full => Some(PlaybackQuality::Half),
            PlaybackQuality::Half => Some(PlaybackQuality::Quarter),
            PlaybackQuality::Quarter => None,
        }
    }

    /// The next higher one, if there is one.
    pub fn higher(self) -> Option<PlaybackQuality> {
        match self {
            PlaybackQuality::Quarter => Some(PlaybackQuality::Half),
            PlaybackQuality::Half => Some(PlaybackQuality::Full),
            _ => None,
        }
    }
}

/// Automatic backups: how often (minutes; 0 off) and how many are kept (E2-09).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackupSettings {
    pub every_min: u32,
    pub keep: u32,
}

impl Default for BackupSettings {
    fn default() -> Self {
        BackupSettings { every_min: 15, keep: 20 }
    }
}

impl crate::sequence::Project {
    pub fn playback_quality(&self) -> PlaybackQuality {
        self.extra.get("playback_quality").and_then(|v| serde_json::from_value(v.clone()).ok()).unwrap_or_default()
    }

    pub fn set_playback_quality(&mut self, q: PlaybackQuality) {
        if q == PlaybackQuality::default() {
            self.extra.remove("playback_quality");
        } else if let Ok(v) = serde_json::to_value(q) {
            self.extra.insert("playback_quality".into(), v);
        }
    }

    pub fn backup_settings(&self) -> BackupSettings {
        self.extra.get("backups").and_then(|v| serde_json::from_value(v.clone()).ok()).unwrap_or_default()
    }

    pub fn set_backup_settings(&mut self, b: BackupSettings) {
        if b == BackupSettings::default() {
            self.extra.remove("backups");
        } else if let Ok(v) = serde_json::to_value(b) {
            self.extra.insert("backups".into(), v);
        }
    }
}

/// How the Media panel orders its list.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PanelSort {
    /// As added.
    #[default]
    Added,
    Name,
    Rating,
    Duration,
}

/// How the Media panel shows the project's media (E2-06), kept with the project.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PanelView {
    /// The list (with details) instead of the grid.
    pub list: bool,
    /// Only clips rated at least this many stars (0: any).
    pub min_rating: u8,
    pub hide_rejected: bool,
    pub sort: PanelSort,
    /// What each row shows.
    pub show_size_rate: bool,
    pub show_codec: bool,
    pub show_timecode: bool,
    pub show_duration: bool,
    pub show_rating: bool,
    pub show_camera: bool,
}

impl Default for PanelView {
    fn default() -> Self {
        PanelView {
            list: false,
            min_rating: 0,
            hide_rejected: false,
            sort: PanelSort::Added,
            show_size_rate: true,
            show_codec: true,
            show_timecode: true,
            show_duration: true,
            show_rating: true,
            show_camera: false,
        }
    }
}

impl crate::sequence::Project {
    pub fn panel_view(&self) -> PanelView {
        self.extra.get("media_panel").and_then(|v| serde_json::from_value(v.clone()).ok()).unwrap_or_default()
    }

    pub fn set_panel_view(&mut self, v: PanelView) {
        if v == PanelView::default() {
            self.extra.remove("media_panel");
        } else if let Ok(j) = serde_json::to_value(v) {
            self.extra.insert("media_panel".into(), j);
        }
    }
}
