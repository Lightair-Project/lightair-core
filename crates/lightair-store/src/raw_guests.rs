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
//! A normal (not raw) recording keeps the same `guests/` folder beside its file (`<file stem>/`),
//! with `guests/guests.json` in place of take.json (`started_ms`, `duration_ms`, `rec`, `guests`).
//!
//! `<rec>` is `raw-<started_ms>` (`rec-<started_ms>` for a normal recording). A guest's start on the recording's clock is their track's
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
    /// Its track's number in the guest's recording (`None`: added by hand).
    pub tag: Option<u8>,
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
    let meta = meta(folder)?;
    let started = meta["started_ms"].as_i64()?;
    let rec = meta["rec"].as_str().map_or_else(|| format!("raw-{started}"), str::to_string);
    Some((started, meta["duration_ms"].as_u64().unwrap_or(0), rec))
}

fn take_json(folder: &Path) -> Option<serde_json::Value> {
    serde_json::from_slice(&std::fs::read(folder.join("take.json")).ok()?).ok()
}

/// What the recording says of itself and its guests: a raw recording's take.json, else a normal
/// recording's `guests/guests.json`.
fn meta(folder: &Path) -> Option<serde_json::Value> {
    take_json(folder)
        .or_else(|| serde_json::from_slice(&std::fs::read(folder.join("guests").join("guests.json")).ok()?).ok())
}

/// Keeps a normal recording's guests beside it (`guests/guests.json`): when it started on this
/// computer's clock, how long it is, its guests' recording's id, and who (key, name, colour).
pub fn write_meta(
    folder: &Path,
    started_ms: i64,
    duration_ms: u64,
    rec: &str,
    guests: &[(String, String, u32)],
) -> std::io::Result<()> {
    let dir = folder.join("guests");
    std::fs::create_dir_all(&dir)?;
    let v = serde_json::json!({
        "started_ms": started_ms,
        "duration_ms": duration_ms,
        "rec": rec,
        "guests": guests.iter().map(|(k, n, c)| serde_json::json!({"key": k, "name": lightair_model::secrets::name(n), "colour": c})).collect::<Vec<_>>(),
    });
    std::fs::write(dir.join("guests.json"), serde_json::to_vec_pretty(&v).map_err(std::io::Error::other)?)
}

/// Where a raw recording was paused, on its own files' clock, and for how long (ms): the host's
/// files leave those stretches out; a guest's own recording runs through them.
pub fn pauses(folder: &Path) -> Vec<(u64, u64)> {
    let Some(take) = take_json(folder) else { return Vec::new() };
    let mut out: Vec<(u64, u64)> = take["pauses"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|p| Some((p["at_ms"].as_u64()?, p["len_ms"].as_u64()?)))
        .filter(|(_, len)| *len > 0)
        .collect();
    out.sort_unstable();
    out
}

/// How many cameras the host's own side recorded (the guests' are lettered after them).
pub fn host_cameras(folder: &Path) -> usize {
    host_pictures(folder).0
}

/// How many cameras and screens the host's own side recorded.
pub fn host_pictures(folder: &Path) -> (usize, usize) {
    let count = |kind: &str| {
        take_json(folder).map_or(0, |t| {
            t["video"].as_array().map_or(0, |v| v.iter().filter(|v| v["kind"].as_str() == Some(kind)).count())
        })
    };
    (count("camera"), count("screen"))
}

/// The folder of the raw recording a guest's file belongs to (`<folder>/guests/<key>/<file>`).
pub fn folder_of(file: &Path) -> Option<PathBuf> {
    let folder = file.parent()?.parent()?.parent()?;
    (file.parent()?.parent()?.file_name()? == "guests").then(|| folder.to_path_buf())
}

/// A raw recording's guests with their files, those still coming among them (read from the
/// disk: not while drawing). A normal recording's too, from its `guests/guests.json`.
pub fn read(folder: &Path) -> Vec<RawGuest> {
    let take = meta(folder).unwrap_or_default();
    let started = take["started_ms"].as_i64();
    let rec = clock(folder).map(|c| c.2);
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
            tag: None,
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
            tag: Some(tag as u8),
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

/// While a guest's file is still coming: the part of it here so far (its pieces from the first
/// on, with none missing), joined into a file of its own beside it, so it can be played and
/// seen. The joined file only grows (each call appends the pieces that came since); it's given a
/// new name each time it has grown (a hard link: the same file, so a reader that opened an
/// earlier name reads on undisturbed, and one that opens the new name sees all of it). Its name
/// now, and how many bytes of the recording it holds; `None` while nothing is here from the
/// start. (The disk: on a thread, every few seconds at most.)
pub fn so_far(file: &GuestFile) -> Option<(PathBuf, u64)> {
    let tag = file.tag?;
    let dir = file.path.parent()?;
    let name = file.path.file_name()?.to_str()?;
    let (stem, ext) = name.rsplit_once('.')?;
    let rec = stem.split('-').take(2).collect::<Vec<_>>().join("-");
    let m: serde_json::Value =
        serde_json::from_slice(&std::fs::read(dir.join(&rec).join("manifest.json")).ok()?).ok()?;
    let pcm = m["tracks"].as_array()?.iter().find(|t| t["tag"].as_u64() == Some(tag as u64))?["container"] == "pcm";
    // the pieces here from the first on, with none missing
    let mut sizes: Vec<(u64, u64)> = m["pieces"]
        .as_array()?
        .iter()
        .filter(|p| p["tag"].as_u64() == Some(tag as u64))
        .filter_map(|p| Some((p["n"].as_u64()?, p["size"].as_u64()?)))
        .collect();
    sizes.sort_unstable();
    let run: Vec<(u64, u64)> =
        sizes.into_iter().enumerate().take_while(|(i, (n, _))| *i as u64 == *n).map(|(_, p)| p).collect();
    if run.is_empty() {
        return None;
    }
    let head = if pcm { 44 } else { 0 };
    let total: u64 = run.iter().map(|p| p.1).sum();
    let grow = dir.join(format!("{stem}.sofar"));
    let have = std::fs::metadata(&grow).map_or(0, |m| m.len());
    let link = dir.join(format!("{stem}.sofar-{total}.{ext}"));
    if have == head + total && link.exists() {
        return Some((link, total));
    }
    use std::io::{Seek, SeekFrom, Write};
    let mut f = std::fs::OpenOptions::new().create(true).read(true).write(true).truncate(false).open(&grow).ok()?;
    let mut at = have.max(head);
    if have > head + total || have < head {
        // (started again: written anew)
        f.set_len(0).ok()?;
        at = head;
    }
    f.seek(SeekFrom::Start(at)).ok()?;
    let mut offset = head;
    for (n, size) in &run {
        let end = offset + size;
        if end > at {
            let part = dir.join(&rec).join(format!("t{tag}-{n:06}.part"));
            let mut p = std::fs::File::open(part).ok()?;
            p.seek(SeekFrom::Start(at - offset)).ok()?;
            std::io::copy(&mut std::io::Read::take(p, end - at), &mut f).ok()?;
            at = end;
        }
        offset = end;
    }
    if pcm {
        let rate = m["tracks"].as_array()?.iter().find(|t| t["tag"].as_u64() == Some(tag as u64))?;
        let (r, c, b) = (
            rate["sampleRate"].as_u64().unwrap_or(48_000) as u32,
            rate["channels"].as_u64().unwrap_or(1) as u16,
            rate["bits"].as_u64().unwrap_or(24) as u16,
        );
        f.seek(SeekFrom::Start(0)).ok()?;
        f.write_all(&wav_header(r, c, b, total)).ok()?;
    }
    f.sync_data().ok()?;
    // a new name for what it is now; the older names go (readers holding them read on)
    if !link.exists() {
        std::fs::hard_link(&grow, &link).ok()?;
    }
    clear_so_far_except(&file.path, Some(&link));
    Some((link, total))
}

/// The joined part of a guest's file and its names, once the file itself is here.
pub fn clear_so_far(file: &Path) {
    clear_so_far_except(file, None);
}

fn clear_so_far_except(file: &Path, keep: Option<&Path>) {
    let (Some(dir), Some(stem)) = (file.parent(), file.file_stem().and_then(|s| s.to_str())) else { return };
    let prefix = format!("{stem}.sofar");
    for p in std::fs::read_dir(dir).into_iter().flatten().flatten().map(|d| d.path()) {
        let mine = p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with(&prefix));
        let whole_one = p.extension().is_some_and(|e| e == "sofar");
        if mine && Some(p.as_path()) != keep && (keep.is_none() || !whole_one) {
            let _ = std::fs::remove_file(p);
        }
    }
}

/// A WAV header for `data_len` bytes of little-endian PCM.
fn wav_header(rate: u32, channels: u16, bits: u16, data_len: u64) -> Vec<u8> {
    let block = channels as u32 * bits as u32 / 8;
    let data = data_len.min(u32::MAX as u64 - 36) as u32;
    let mut h = Vec::with_capacity(44);
    h.extend_from_slice(b"RIFF");
    h.extend_from_slice(&(36 + data).to_le_bytes());
    h.extend_from_slice(b"WAVEfmt ");
    h.extend_from_slice(&16u32.to_le_bytes());
    h.extend_from_slice(&1u16.to_le_bytes());
    h.extend_from_slice(&channels.to_le_bytes());
    h.extend_from_slice(&rate.to_le_bytes());
    h.extend_from_slice(&(rate * block).to_le_bytes());
    h.extend_from_slice(&(block as u16).to_le_bytes());
    h.extend_from_slice(&bits.to_le_bytes());
    h.extend_from_slice(b"data");
    h.extend_from_slice(&data.to_le_bytes());
    h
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
