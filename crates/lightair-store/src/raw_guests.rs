//! A raw recording's remote guests: who they were and each one's own files, recorded in their
//! browser and sent here after (or during) the show, lined up with the host's files by time.
//!
//! ```text
//! Raw 2026-12-21 20.00.00.lightair-raw/
//! ├─ take.json                        "started_ms" (this computer's clock), "duration_ms", and
//! │                                   "guests": [{key, name, colour}] once it stops
//! └─ guests/
//!    ├─ <key>/                        one guest (their Guest source's id)
//!    │  ├─ <rec>/manifest.json        their tracks as their page announced them (kind,
//!    │  │                             container, "macStartedAt": the first frame's capture time on
//!    │  │                             this computer's clock), the pieces here, which are whole
//!    │  ├─ <rec>/t<tag>-<n>.part      pieces waiting to be joined
//!    │  └─ <rec>-<tag>-<kind>.<ext>   each track's file, there only once whole and made proper
//!    └─ added/<file> and <file>.json  files added by hand (Add a guest's file…) and where each goes
//! ```
//!
//! `<rec>` is `raw-<started_ms>`. A guest's start on the recording's clock is their track's
//! `macStartedAt` less the recording's `started_ms` (both this computer's clock: the guest's
//! page clock is measured against it over the call, the smallest round trip winning).

use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

/// What a guest's file is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GuestKind {
    Camera,
    Screen,
    Voice,
}

impl GuestKind {
    pub fn word(self) -> &'static str {
        match self {
            GuestKind::Camera => "Camera",
            GuestKind::Screen => "Screen",
            GuestKind::Voice => "Voice",
        }
    }

    /// A picture (a camera or a screen).
    pub fn picture(self) -> bool {
        self != GuestKind::Voice
    }
}

/// How a file added by hand was lined up.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Placed {
    /// It's a guest's own file (named for them, as their page names it): where their track
    /// started, as their page said during the show.
    ByGuest,
    /// By the time the file itself says it was made.
    ByFile,
    /// Nothing said when: at the recording's start, to be slid into place.
    AtStart,
}

/// Where a file added by hand goes (`guests/added/<file>.json`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Added {
    /// The guest it's from (their key), when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guest: Option<String>,
    pub kind: GuestKind,
    /// Where it starts on the recording's clock (ms; negative: before the recording started).
    pub at_ms: i64,
    pub placed: Placed,
}

/// One of a guest's files.
#[derive(Debug, Clone, PartialEq)]
pub struct GuestFile {
    pub kind: GuestKind,
    /// Where it is, or will be once it's here.
    pub path: PathBuf,
    /// A picture whose own sound is the guest's voice (their microphone recorded with it, and no
    /// file of the voice on its own).
    pub has_voice: bool,
    /// Where it starts on the recording's clock (ms after the recording started; negative:
    /// before), when known.
    pub at_ms: Option<i64>,
    /// Whole and made proper: it can be read now.
    pub here: bool,
    /// When it was written, once here.
    pub arrived: Option<SystemTime>,
    /// How much of it is here so far (ms of recording), while it's coming.
    pub received_ms: u64,
    /// Added by hand, and how it was lined up.
    pub added: Option<Placed>,
}

/// A guest of a raw recording.
#[derive(Debug, Clone, PartialEq)]
pub struct RawGuest {
    /// Their folder's name under `guests/` (their Guest source's id), or `added` for a file
    /// added by hand that isn't anyone's.
    pub key: String,
    pub name: String,
    /// Their colour (0xRRGGBB): their mixer strip's, as the recording kept it.
    pub colour: Option<u32>,
    pub files: Vec<GuestFile>,
}

impl RawGuest {
    /// Any of their files still to come.
    pub fn coming(&self) -> bool {
        self.files.iter().any(|f| !f.here)
    }

    /// Their pictures (cameras and screens).
    pub fn pictures(&self) -> impl Iterator<Item = &GuestFile> {
        self.files.iter().filter(|f| f.kind.picture())
    }

    /// Their voice: a file of its own, else the picture recorded with their microphone.
    pub fn voice(&self) -> Option<&GuestFile> {
        self.files.iter().find(|f| f.kind == GuestKind::Voice).or_else(|| self.files.iter().find(|f| f.has_voice))
    }
}

/// A raw recording's clock: its start on this computer's clock (ms since the epoch), how long it
/// is, and its guests' recording's id (`raw-<started_ms>`).
pub fn clock(folder: &Path) -> Option<(i64, u64, String)> {
    let take = take_json(folder)?;
    let started = take["started_ms"].as_i64()?;
    Some((started, take["duration_ms"].as_u64().unwrap_or(0), format!("raw-{started}")))
}

fn take_json(folder: &Path) -> Option<serde_json::Value> {
    serde_json::from_slice(&std::fs::read(folder.join("take.json")).ok()?).ok()
}

/// How many cameras the host's own side recorded (the guests' are lettered after them).
pub fn host_cameras(folder: &Path) -> usize {
    take_json(folder).map_or(0, |t| {
        t["video"].as_array().map_or(0, |v| v.iter().filter(|v| v["kind"].as_str() == Some("camera")).count())
    })
}

/// The folder of the raw recording a guest's file belongs to (`<folder>/guests/<key>/<file>`).
pub fn folder_of(file: &Path) -> Option<PathBuf> {
    let folder = file.parent()?.parent()?.parent()?;
    (file.parent()?.parent()?.file_name()? == "guests").then(|| folder.to_path_buf())
}

/// A raw recording's guests with their files, those still coming among them (read from the
/// disk: not while drawing).
pub fn read(folder: &Path) -> Vec<RawGuest> {
    let take = take_json(folder).unwrap_or_default();
    let started = take["started_ms"].as_i64();
    let rec = started.map(|s| format!("raw-{s}"));
    let known: Vec<&serde_json::Value> = take["guests"].as_array().map(|a| a.iter().collect()).unwrap_or_default();
    let dir = folder.join("guests");
    let mut keys: Vec<String> = std::fs::read_dir(&dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|d| d.path().is_dir())
        .map(|d| d.file_name().to_string_lossy().into_owned())
        .filter(|k| k != "added")
        .collect();
    // in the order the recording kept them (the mixer's), then any others
    keys.sort_by_key(|k| (known.iter().position(|g| g["key"].as_str() == Some(k)).unwrap_or(usize::MAX), k.clone()));
    let mut out: Vec<RawGuest> = keys
        .into_iter()
        .map(|key| {
            let entry = known.iter().find(|g| g["key"].as_str() == Some(&key));
            let files =
                rec.as_deref().map(|rec| own_files(&dir.join(&key), rec, started.unwrap_or(0))).unwrap_or_default();
            RawGuest {
                name: entry
                    .and_then(|g| g["name"].as_str())
                    .filter(|n| !n.trim().is_empty())
                    .unwrap_or("Guest")
                    .to_string(),
                colour: entry.and_then(|g| g["colour"].as_u64()).map(|c| c as u32 & 0xFF_FFFF),
                key,
                files,
            }
        })
        .filter(|g| !g.files.is_empty())
        .collect();
    // files added by hand: a guest's goes with them (in place of theirs that hasn't come)
    for (path, added) in added_files(folder) {
        let file = GuestFile {
            kind: added.kind,
            arrived: std::fs::metadata(&path).and_then(|m| m.modified()).ok(),
            path: path.clone(),
            has_voice: added.kind.picture() && added.guest.is_none(),
            at_ms: Some(added.at_ms),
            here: true,
            received_ms: 0,
            added: Some(added.placed),
        };
        match added.guest.as_ref().and_then(|k| out.iter_mut().find(|g| g.key == *k)) {
            Some(g) => {
                g.files.retain(|f| f.here || f.kind != added.kind);
                let has_voice = file.kind.picture() && g.voice().is_none();
                g.files.push(GuestFile { has_voice, ..file });
            }
            None => out.push(RawGuest { key: "added".into(), name: name_in(&path), colour: None, files: vec![file] }),
        }
    }
    out
}

/// A guest's own files, from their manifest for `rec`.
fn own_files(dir: &Path, rec: &str, started: i64) -> Vec<GuestFile> {
    let Ok(text) = std::fs::read(dir.join(rec).join("manifest.json")) else { return Vec::new() };
    let Ok(m) = serde_json::from_slice::<serde_json::Value>(&text) else { return Vec::new() };
    let tracks: Vec<&serde_json::Value> = m["tracks"].as_array().map(|a| a.iter().collect()).unwrap_or_default();
    let has = |kind: &str, container: Option<&str>| {
        tracks
            .iter()
            .any(|t| t["kind"].as_str() == Some(kind) && container.is_none_or(|c| t["container"].as_str() == Some(c)))
    };
    // the voice on its own (lossless, or a sound-only recording) or with the first picture (the
    // screen when shared, else the camera), as the page records them
    let voice_apart = has("audio", None);
    let voice_with = if has("screen", None) { "screen" } else { "camera" };
    let mut out = Vec::new();
    for t in tracks {
        let (Some(tag), Some(kind)) = (t["tag"].as_u64(), t["kind"].as_str()) else { continue };
        let container = t["container"].as_str().unwrap_or("webm");
        let ext = match container {
            "pcm" => "wav",
            "mp4" => "mp4",
            _ => "webm",
        };
        let path = dir.join(format!("{rec}-{tag}-{kind}.{ext}"));
        let here = t["whole"] == true && path.is_file();
        let at = t["macStartedAt"].as_i64().filter(|s| *s > 0).map(|s| s - started);
        let received_ms = m["pieces"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|p| p["tag"].as_u64() == Some(tag))
            .filter_map(|p| p["ms"].as_u64())
            .sum();
        let gk = match kind {
            "audio" => GuestKind::Voice,
            "screen" => GuestKind::Screen,
            _ => GuestKind::Camera,
        };
        out.push(GuestFile {
            kind: gk,
            arrived: here.then(|| std::fs::metadata(&path).and_then(|m| m.modified()).ok()).flatten(),
            path,
            has_voice: !voice_apart && kind == voice_with,
            at_ms: at,
            here,
            received_ms,
            added: None,
        });
    }
    // several voices (a microphone that couldn't be switched in place starts a new one): the
    // first is the voice; a lossless one before any other
    out.sort_by_key(|f| {
        (f.kind != GuestKind::Camera && f.kind != GuestKind::Screen, f.path.extension() != Some("wav".as_ref()))
    });
    out
}

/// The files added by hand, with where each goes.
fn added_files(folder: &Path) -> Vec<(PathBuf, Added)> {
    let dir = folder.join("guests").join("added");
    let mut out: Vec<(PathBuf, Added)> = std::fs::read_dir(&dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|d| d.path())
        .filter(|p| p.is_file() && kind_by_name(p).is_some())
        .map(|p| {
            let added = std::fs::read(sidecar(&p))
                .ok()
                .and_then(|b| serde_json::from_slice::<Added>(&b).ok())
                .unwrap_or(Added {
                    guest: None,
                    kind: kind_by_name(&p).unwrap_or(GuestKind::Camera),
                    at_ms: 0,
                    placed: Placed::AtStart,
                });
            (p, added)
        })
        .collect();
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

/// Whose a file added by hand is, by its name: the guest's page names its downloads
/// "<show> - <their name> - <camera|sound>", else the whole name.
fn name_in(path: &Path) -> String {
    let stem = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let parts: Vec<&str> = stem.split(" - ").map(str::trim).collect();
    match parts.as_slice() {
        [.., name, kind]
            if parts.len() >= 3 && ["camera", "sound", "screen", "audio"].contains(&kind.to_lowercase().as_str()) =>
        {
            name.to_string()
        }
        _ => stem,
    }
}

/// What a file is by its name's extension: a picture, or sound only.
pub fn kind_by_name(path: &Path) -> Option<GuestKind> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    match ext.as_str() {
        "webm" | "mp4" | "mkv" | "mov" | "m4v" => Some(GuestKind::Camera),
        "wav" | "m4a" | "ogg" | "opus" | "mp3" | "flac" | "aac" => Some(GuestKind::Voice),
        _ => None,
    }
}

/// Where a file added by hand keeps where it goes.
pub fn sidecar(file: &Path) -> PathBuf {
    let mut name = file.file_name().unwrap_or_default().to_os_string();
    name.push(".json");
    file.with_file_name(name)
}

/// Keeps where a file added by hand goes.
pub fn write_added(file: &Path, added: &Added) -> std::io::Result<()> {
    std::fs::write(sidecar(file), serde_json::to_vec_pretty(added).map_err(std::io::Error::other)?)
}
