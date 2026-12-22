//! A workspace's recordings index (docs/plans/screen-studio.md, "Library"): every recording, clip,
//! multitrack set, studio_take and export the workspace made, at `<workspace>/recordings/index.json`.
//!
//! The media stays where it was recorded; the index points at it. A file that has moved shows
//! as missing until it's located again ([`Index::relink`], [`Index::locate_in`]). Nothing here
//! deletes media: taking an item away moves its files to the Trash ([`Index::trash`]).

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use lightair_model::Id;
use serde::{Deserialize, Serialize};

/// What an item is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// The program, one file per canvas.
    Recording,
    /// A recording made with Raw on: the finished video ([`File::program`]; none in one from before
    /// Raw was a switch, or a sound-only one), and in a folder beside it everything in it on its own,
    /// for the Editor: each object on air (picture only), each strip whose raw REC is lit and the
    /// master as sound files, and the pointer, clicks and keys (docs/plans/raw-recording.md).
    #[serde(alias = "take")]
    StudioTake,
    /// A replay clip.
    Clip,
    /// Multitrack audio files.
    Multitrack,
    /// Made in the Editor.
    Export,
}

impl Kind {
    pub const ALL: [Kind; 5] = [Kind::Recording, Kind::StudioTake, Kind::Clip, Kind::Multitrack, Kind::Export];

    pub fn label(self) -> &'static str {
        match self {
            Kind::Recording => "Recording",
            Kind::StudioTake => "Raw",
            Kind::Clip => "Clip",
            Kind::Multitrack => "Multitrack audio",
            Kind::Export => "Export",
        }
    }
}

/// One file of an item.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct File {
    pub path: PathBuf,
    /// The canvas it holds ("Landscape", "Vertical"), for a recording of several.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[serde(alias = "format")]
    pub canvas: Option<String>,
    /// What a studio_take recorded into it: "Screen", "Camera"…
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub track: Option<String>,
    /// The finished video, beside a raw recording's parts.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub program: bool,
}

impl File {
    pub fn new(path: PathBuf) -> File {
        File { path, canvas: None, track: None, program: false }
    }
}

/// A marker: when (from the start, ms) and what.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Marker {
    pub at_ms: u64,
    pub label: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Item {
    pub id: Id,
    pub kind: Kind,
    pub title: String,
    pub files: Vec<File>,
    /// When it started, Unix time in ms.
    pub started_ms: i64,
    /// Its length, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub markers: Vec<Marker>,
    /// A still, in the workspace's `recordings/thumbnails`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thumbnail: Option<PathBuf>,
    /// For an export: the item it was made from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<Id>,
}

impl Item {
    pub fn new(kind: Kind, title: impl Into<String>, files: Vec<File>, started_ms: i64) -> Self {
        Item {
            id: Id::new(),
            kind,
            title: title.into(),
            files,
            started_ms,
            duration_ms: None,
            markers: Vec::new(),
            thumbnail: None,
            from: None,
        }
    }

    /// Its files that aren't where the index says.
    pub fn missing(&self) -> Vec<&Path> {
        self.files.iter().map(|f| f.path.as_path()).filter(|p| !p.exists()).collect()
    }

    /// The folder a raw recording's parts are in.
    pub fn raw_folder(&self) -> Option<PathBuf> {
        let folder = |f: &File| f.path.parent().filter(|p| is_raw_folder(p)).map(Path::to_path_buf);
        self.files.iter().filter(|_| self.kind == Kind::StudioTake).find_map(folder)
    }

    /// Its finished videos: one a canvas, and one a part of a recording split into several. (A raw
    /// recording's parts aren't.)
    pub fn videos(&self) -> impl Iterator<Item = &File> {
        let raw = self.kind == Kind::StudioTake;
        self.files.iter().filter(move |f| if raw { f.program } else { is_video(&f.path) })
    }

    /// The file it's known by, of those that are there: its finished video, else its first.
    pub fn main_file(&self) -> Option<&Path> {
        self.videos().chain(&self.files).map(|f| f.path.as_path()).find(|p| p.is_file())
    }

    /// Bytes on disk: of its finished videos, and of everything else (a raw recording's whole folder).
    pub fn sizes(&self) -> (u64, u64) {
        let size = |p: &Path| fs::metadata(p).map_or(0, |m| m.len());
        let videos: Vec<&Path> = self.videos().map(|f| f.path.as_path()).collect();
        let folder = self.raw_folder();
        let inside = |p: &Path| folder.as_ref().is_some_and(|f| p.starts_with(f));
        let rest = self.files.iter().map(|f| f.path.as_path()).filter(|p| !videos.contains(p) && !inside(p));
        // (a package's video is in its folder)
        let theirs: u64 = videos.iter().map(|p| size(p)).sum();
        let within: u64 = videos.iter().filter(|p| inside(p)).map(|p| size(p)).sum();
        let parts = folder.as_deref().map_or(0, folder_bytes).saturating_sub(within);
        (theirs, parts + rest.map(size).sum::<u64>())
    }

    /// Bytes on disk (files that exist).
    pub fn bytes(&self) -> u64 {
        let (videos, rest) = self.sizes();
        videos + rest
    }

    /// Whether `query` is in its title, a file name or a marker (any case).
    pub fn matches(&self, query: &str) -> bool {
        let q = query.to_lowercase();
        q.is_empty()
            || self.title.to_lowercase().contains(&q)
            || self.markers.iter().any(|m| m.label.to_lowercase().contains(&q))
            || self
                .files
                .iter()
                .any(|f| f.path.file_name().is_some_and(|n| n.to_string_lossy().to_lowercase().contains(&q)))
    }
}

/// A workspace's index.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Index {
    #[serde(default)]
    pub items: Vec<Item>,
}

/// The index file of the workspace package at `workspace`.
pub fn index_path(workspace: &Path) -> PathBuf {
    workspace.join("recordings").join("index.json")
}

/// Where a workspace's thumbnails go.
pub fn thumbnails_dir(workspace: &Path) -> PathBuf {
    workspace.join("recordings").join("thumbnails")
}

/// Video and audio files Lightair can list (Add existing recordings).
pub const MEDIA_EXTENSIONS: &[&str] = &["mp4", "mov", "mkv", "m4v", "flv", "ts", "wav", "m4a", "mp3", "aac", "flac"];

fn is_video(path: &Path) -> bool {
    path.extension().is_some_and(|e| ["mp4", "mov", "mkv", "m4v", "flv", "ts"].iter().any(|v| e.eq_ignore_ascii_case(v)))
}

/// Everything in a folder and the folders in it.
fn folder_bytes(folder: &Path) -> u64 {
    let entries = fs::read_dir(folder).into_iter().flatten().flatten();
    entries
        .map(|e| match e.metadata() {
            Ok(m) if m.is_dir() => folder_bytes(&e.path()),
            Ok(m) => m.len(),
            Err(_) => 0,
        })
        .sum()
}

/// Copies a folder and everything in it to `to` (made if it isn't there).
fn copy_folder(from: &Path, to: &Path) -> io::Result<()> {
    fs::create_dir_all(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let there = to.join(entry.file_name());
        match entry.file_type()?.is_dir() {
            true => copy_folder(&entry.path(), &there)?,
            false => fs::copy(entry.path(), there).map(|_| ())?,
        }
    }
    Ok(())
}

fn is_media(path: &Path) -> bool {
    path.extension().is_some_and(|e| MEDIA_EXTENSIONS.iter().any(|m| e.eq_ignore_ascii_case(m)))
}

impl Index {
    /// The workspace's index (empty when it has none yet).
    pub fn load(workspace: &Path) -> Index {
        fs::read(index_path(workspace)).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
    }

    /// Writes it (whole, through a temporary file, so a crash never leaves half an index).
    pub fn save(&self, workspace: &Path) -> io::Result<()> {
        let path = index_path(workspace);
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        let tmp = path.with_extension("json.tmp");
        fs::write(&tmp, serde_json::to_vec_pretty(self).map_err(io::Error::other)?)?;
        fs::rename(tmp, path)
    }

    /// Adds an item to the workspace's index on disk (read, add, write: other windows may have
    /// added items since this one loaded).
    pub fn add_to(workspace: &Path, item: Item) -> io::Result<()> {
        let mut index = Index::load(workspace);
        index.items.retain(|i| i.id != item.id);
        index.items.push(item);
        index.save(workspace)
    }

    pub fn get(&self, id: Id) -> Option<&Item> {
        self.items.iter().find(|i| i.id == id)
    }

    pub fn get_mut(&mut self, id: Id) -> Option<&mut Item> {
        self.items.iter_mut().find(|i| i.id == id)
    }

    /// Newest first.
    pub fn newest_first(&self) -> Vec<&Item> {
        let mut v: Vec<&Item> = self.items.iter().collect();
        v.sort_by_key(|i| std::cmp::Reverse(i.started_ms));
        v
    }

    /// Whether some item has this file.
    pub fn has_file(&self, path: &Path) -> bool {
        self.items.iter().any(|i| i.files.iter().any(|f| f.path == path))
    }

    /// Points an item's file at where it is now. Returns whether the item had it.
    pub fn relink(&mut self, id: Id, old: &Path, new: &Path) -> bool {
        let Some(item) = self.get_mut(id) else { return false };
        let Some(file) = item.files.iter_mut().find(|f| f.path == old) else { return false };
        file.path = new.to_path_buf();
        true
    }

    /// Finds missing files in `folder` and its subfolders ([`crate::moved::find`]: by name, then
    /// the same name with another extension, then the same length), and points the index at those
    /// found once. Returns how many were found.
    pub fn locate_in(&mut self, folder: &Path) -> usize {
        let wanted: Vec<(PathBuf, u64)> = self
            .items
            .iter()
            .flat_map(|i| i.files.iter().map(move |f| (f, i.duration_ms.unwrap_or(0))))
            .filter(|(f, _)| !f.path.exists())
            .map(|(f, d)| (f.path.clone(), d))
            .collect();
        if wanted.is_empty() {
            return 0;
        }
        let found = crate::moved::find(folder, true, &wanted, &mp4_duration_ms);
        let mut n = 0;
        for item in &mut self.items {
            for file in &mut item.files {
                if let Some((_, there)) = found.iter().find(|(old, _)| *old == file.path)
                    && let [only] = there.as_slice()
                {
                    file.path = only.clone();
                    n += 1;
                }
            }
        }
        n
    }

    /// The media in `folder` (not in subfolders) that no item has, as items: one per file,
    /// started when the file was last written. Their lengths are read from MP4 and MOV files.
    pub fn existing_in(&self, folder: &Path) -> Vec<Item> {
        let Ok(entries) = fs::read_dir(folder) else { return Vec::new() };
        let mut out = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            // a raw recording (or a package of one from someone else): all its files, as one item
            if path.is_dir() && is_raw_folder(&path) {
                if let Some(item) = studio_take_item(&path).filter(|i| !i.files.iter().any(|f| self.has_file(&f.path)))
                {
                    out.push(item);
                }
                continue;
            }
            if !path.is_file() || !is_media(&path) || self.has_file(&path) {
                continue;
            }
            let started_ms = entry
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_millis() as i64);
            let title = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
            let audio = path
                .extension()
                .is_some_and(|e| ["wav", "m4a", "mp3", "aac", "flac"].iter().any(|a| e.eq_ignore_ascii_case(a)));
            let kind = if audio { Kind::Multitrack } else { Kind::Recording };
            let mut item = Item::new(kind, title, vec![File::new(path.clone())], started_ms);
            item.duration_ms = mp4_duration_ms(&path);
            out.push(item);
        }
        // (a raw recording's finished video is that recording's)
        let theirs: Vec<PathBuf> =
            out.iter().filter(|i| i.kind == Kind::StudioTake).flat_map(|i| i.videos().map(|f| f.path.clone())).collect();
        out.retain(|i| i.kind == Kind::StudioTake || !i.files.iter().any(|f| theirs.contains(&f.path)));
        out.sort_by_key(|i| i.started_ms);
        out
    }

    /// Takes an item away: its files (a raw recording's folder whole) go to the Trash through `trash`
    /// (they can be put back), then it leaves the index. If any file can't go to the Trash, the item stays (with the
    /// files that did go marked missing) and the error is returned: nothing is deleted outright.
    pub fn trash(&mut self, id: Id, trash: impl Fn(&Path) -> io::Result<()>) -> io::Result<()> {
        let Some(item) = self.get(id) else { return Ok(()) };
        if let Some(folder) = item.raw_folder().filter(|f| f.exists()) {
            trash(&folder)?;
        }
        for file in &item.files {
            if file.path.exists() {
                trash(&file.path)?;
            }
        }
        // its thumbnail is Lightair's own
        if let Some(t) = &item.thumbnail {
            let _ = fs::remove_file(t);
        }
        self.items.retain(|i| i.id != id);
        Ok(())
    }

    /// A copy of an item, its files copied beside the originals ("… copy.mp4"). Returns the
    /// new item (also added).
    pub fn duplicate(&mut self, id: Id) -> io::Result<Item> {
        let item = self.get(id).cloned().ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
        let mut copy = item.clone();
        copy.id = Id::new();
        copy.title = format!("{} copy", item.title);
        copy.thumbnail = None;
        // (a raw recording's folder is copied whole)
        let folder = item.raw_folder().map(|f| (free_name(&f, "copy"), f));
        if let Some((to, from)) = &folder {
            copy_folder(from, to)?;
        }
        for file in &mut copy.files {
            if let Some((to, from)) = &folder
                && let Ok(inside) = file.path.strip_prefix(from)
            {
                file.path = to.join(inside);
                continue;
            }
            let to = free_name(&file.path, "copy");
            fs::copy(&file.path, &to)?;
            file.path = to;
        }
        if let Some(t) = &item.thumbnail {
            let to = t.with_file_name(format!("{}.png", copy.id));
            if fs::copy(t, &to).is_ok() {
                copy.thumbnail = Some(to);
            }
        }
        // (the copy's folder names the copy's video)
        if let Some((folder, _)) = &folder {
            name_videos(folder, &copy)?;
        }
        self.items.push(copy.clone());
        Ok(copy)
    }

    /// Bytes on disk, all items.
    pub fn bytes(&self) -> u64 {
        self.items.iter().map(Item::bytes).sum()
    }
}

/// A raw recording's folder's extension (`Raw 2026-12-20 16.30.04.lightair-raw`).
pub const RAW_EXT: &str = "lightair-raw";

/// Whether `path` is a raw recording's folder by its name: `.lightair-raw`, or `.lightair-take`
/// as they were named before.
pub fn is_raw_folder(path: &Path) -> bool {
    path.extension().is_some_and(|e| e == RAW_EXT || e == "lightair-take")
}

/// What a raw recording's folder says of it while it records, every few seconds: `take.json` as it
/// would be if it stopped there. [`finish_cut_short`] makes it that.
pub const UNFINISHED: &str = "take.recording.json";

/// Writes in a raw recording's folder which finished videos are `item`'s.
fn name_videos(folder: &Path, item: &Item) -> io::Result<()> {
    let path = folder.join("take.json");
    let Some(mut take) = fs::read(&path).ok().and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok()) else {
        return Ok(());
    };
    let names = item.videos().filter_map(|f| f.path.file_name());
    for (video, name) in take["program"].as_array_mut().into_iter().flatten().zip(names) {
        video["file"] = name.to_string_lossy().into();
    }
    fs::write(path, serde_json::to_vec_pretty(&take).map_err(io::Error::other)?)
}

/// The workspace's raw recordings that were cut short (Lightair ended while they recorded) made whole
/// as far as they got: `take.json` from what was last written of it, and the item's files and
/// length. Not while one records. How many there were.
pub fn finish_cut_short(workspace: &Path) -> usize {
    let mut index = Index::load(workspace);
    let mut n = 0;
    for item in index.items.iter_mut().filter(|i| i.kind == Kind::StudioTake) {
        let Some(folder) = item.raw_folder() else { continue };
        if folder.join("take.json").exists() || fs::rename(folder.join(UNFINISHED), folder.join("take.json")).is_err() {
            continue;
        }
        let Some(found) = studio_take_item(&folder) else { continue };
        let mut files = found.files;
        files.extend(item.files.iter().filter(|f| f.path.exists()).cloned());
        let mut seen: Vec<PathBuf> = Vec::new();
        files.retain(|f| {
            let new = f.path.exists() && !seen.contains(&f.path);
            seen.push(f.path.clone());
            new
        });
        item.files = files;
        item.duration_ms = item.duration_ms.or(found.duration_ms);
        if item.markers.is_empty() {
            item.markers = found.markers;
        }
        n += 1;
    }
    if n > 0 {
        let _ = index.save(workspace);
    }
    n
}

/// A raw recording's folder as an item: its files, from its take.json, and its finished videos (in
/// the folder, as a package has them, or beside it).
pub fn studio_take_item(folder: &Path) -> Option<Item> {
    let studio_take: serde_json::Value = serde_json::from_slice(&fs::read(folder.join("take.json")).ok()?).ok()?;
    let mut files: Vec<File> = studio_take["video"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|v| {
            Some(File { track: v["name"].as_str().map(String::from), ..File::new(folder.join(v["file"].as_str()?)) })
        })
        .collect();
    files.extend(
        studio_take["audio"].as_array().into_iter().flatten().filter_map(|a| Some(File::new(folder.join(a.as_str()?)))),
    );
    // its bus, mix and master sound files (not among `audio`: they aren't played with the tracks)
    for t in studio_take["audio_tracks"].as_array().into_iter().flatten() {
        if let Some(file) = t["file"].as_str().map(|f| folder.join(f))
            && !files.iter().any(|f| f.path == file)
        {
            files.push(File { track: t["name"].as_str().map(String::from), ..File::new(file) });
        }
    }
    for extra in ["input.bin", "take.json", "edit.json"] {
        if folder.join(extra).exists() {
            files.push(File::new(folder.join(extra)));
        }
    }
    for v in studio_take["program"].as_array().into_iter().flatten() {
        // (a name, never a way out of the folder)
        let Some(name) = v["file"].as_str().and_then(|f| Path::new(f).file_name()) else { continue };
        let places = [Some(folder), folder.parent()];
        if let Some(path) = places.into_iter().flatten().map(|d| d.join(name)).find(|p| p.is_file()) {
            files.push(File { canvas: v["canvas"].as_str().map(String::from), program: true, ..File::new(path) });
        }
    }
    let title = folder.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let mut item = Item::new(Kind::StudioTake, title, files, studio_take["started_ms"].as_i64().unwrap_or(0));
    item.duration_ms = studio_take["duration_ms"].as_u64();
    item.markers = serde_json::from_value(studio_take["markers"].clone()).unwrap_or_default();
    Some(item)
}

/// Copies a raw recording, its finished video and its edit into `to` as a package (a `.lightair-raw`
/// folder) to give to someone else or keep. Returns the package.
pub fn export_package(item: &Item, edit: Option<&Path>, to: &Path) -> io::Result<PathBuf> {
    let name = format!("{}.{RAW_EXT}", item.title.replace(['/', ':', '\\'], "-"));
    let package = (1..)
        .map(|n| {
            if n == 1 {
                to.join(&name)
            } else {
                to.join(name.replace(&format!(".{RAW_EXT}"), &format!(" {n}.{RAW_EXT}")))
            }
        })
        .find(|p| !p.exists())
        .unwrap_or_else(|| to.join(&name));
    fs::create_dir_all(&package)?;
    // (its folder whole: its widgets' data, pictures and guests' files are in folders of their own)
    let folder = item.raw_folder();
    if let Some(folder) = &folder {
        copy_folder(folder, &package)?;
    }
    let outside = |f: &&File| folder.as_ref().is_none_or(|d| !f.path.starts_with(d));
    for f in item.files.iter().filter(outside).filter(|f| f.path.exists()) {
        fs::copy(&f.path, package.join(f.path.file_name().unwrap_or_default()))?;
    }
    if let Some(e) = edit.filter(|e| e.exists()) {
        fs::copy(e, package.join("edit.json"))?;
    }
    Ok(package)
}

/// Moves an item from one workspace's index to another's (its thumbnail too). Returns whether
/// `from` had it.
pub fn move_item(from: &Path, to: &Path, id: Id) -> io::Result<bool> {
    let mut source = Index::load(from);
    let Some(pos) = source.items.iter().position(|i| i.id == id) else { return Ok(false) };
    let mut item = source.items.remove(pos);
    if let Some(t) = item.thumbnail.take() {
        let dir = thumbnails_dir(to);
        fs::create_dir_all(&dir)?;
        let new = dir.join(t.file_name().unwrap_or_default());
        if fs::rename(&t, &new).is_ok() || fs::copy(&t, &new).is_ok() {
            item.thumbnail = Some(new);
        }
    }
    Index::add_to(to, item)?;
    source.save(from)?;
    Ok(true)
}

/// "name copy.ext", or "name copy 2.ext"… whichever doesn't exist yet.
fn free_name(path: &Path, word: &str) -> PathBuf {
    let stem = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let ext = path.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
    (1..)
        .map(|n| {
            let name = if n == 1 { format!("{stem} {word}{ext}") } else { format!("{stem} {word} {n}{ext}") };
            path.with_file_name(name)
        })
        .find(|p| !p.exists())
        .unwrap_or_else(|| path.to_path_buf())
}

/// The length of an MP4 or MOV file, from its movie header (`moov/mvhd`).
pub fn mp4_duration_ms(path: &Path) -> Option<u64> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = fs::File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    // top-level boxes until moov
    let mut at = 0u64;
    let moov = loop {
        if at + 8 > len {
            return None;
        }
        f.seek(SeekFrom::Start(at)).ok()?;
        let mut head = [0u8; 16];
        f.read_exact(&mut head[..8]).ok()?;
        let mut size = u32::from_be_bytes(head[..4].try_into().ok()?) as u64;
        let mut header = 8;
        if size == 1 {
            f.read_exact(&mut head[8..16]).ok()?;
            size = u64::from_be_bytes(head[8..16].try_into().ok()?);
            header = 16;
        } else if size == 0 {
            size = len - at;
        }
        if size < header {
            return None;
        }
        if &head[4..8] == b"moov" {
            break (at + header, at + size);
        }
        at += size;
    };
    // mvhd inside moov
    let mut at = moov.0;
    while at + 8 <= moov.1 {
        f.seek(SeekFrom::Start(at)).ok()?;
        let mut head = [0u8; 8];
        f.read_exact(&mut head).ok()?;
        let size = u32::from_be_bytes(head[..4].try_into().ok()?) as u64;
        if size < 8 {
            return None;
        }
        if &head[4..8] == b"mvhd" {
            let mut body = [0u8; 32];
            f.read_exact(&mut body).ok()?;
            let (scale, duration) = if body[0] == 1 {
                // version 1: 64-bit times
                (
                    u32::from_be_bytes(body[20..24].try_into().ok()?) as u64,
                    u64::from_be_bytes(body[24..32].try_into().ok()?),
                )
            } else {
                (
                    u32::from_be_bytes(body[12..16].try_into().ok()?) as u64,
                    u32::from_be_bytes(body[16..20].try_into().ok()?) as u64,
                )
            };
            return (scale > 0).then(|| duration * 1000 / scale);
        }
        at += size;
    }
    None
}
