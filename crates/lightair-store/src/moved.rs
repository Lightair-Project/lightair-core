//! Finding files that moved: the Library's Locate… and the Editor's Relink Media look for them
//! in a folder the same way ([`find`]).

use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// Files looked at in a folder, and how many are opened to compare lengths.
const SCAN_LIMIT: usize = 100_000;
const PROBE_LIMIT: usize = 400;
const MEDIA_EXTENSIONS: &[&str] = &[
    "mp4", "mov", "m4v", "mkv", "webm", "avi", "mxf", "mts", "m2ts", "mp3", "wav", "aif", "aiff", "m4a", "flac", "ogg",
    "aac", "opus", "png", "jpg", "jpeg", "heic", "tif", "tiff", "gif", "webp",
];

/// What was found for one wanted file: its old path and the matches.
pub type Found = (PathBuf, Vec<PathBuf>);

fn lower_name(p: &Path) -> String {
    p.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default()
}

fn lower_stem(p: &Path) -> String {
    p.file_stem().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default()
}

fn is_media_file(p: &Path) -> bool {
    p.extension().is_some_and(|e| MEDIA_EXTENSIONS.contains(&e.to_string_lossy().to_lowercase().as_str()))
}

/// The files under `folder` (and its folders, when `deep`), without hidden ones.
fn walk(folder: &Path, deep: bool) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![(folder.to_path_buf(), 0usize)];
    while let Some((dir, depth)) = stack.pop() {
        let Ok(read) = std::fs::read_dir(&dir) else { continue };
        for e in read.flatten() {
            if out.len() >= SCAN_LIMIT {
                return out;
            }
            if e.file_name().to_string_lossy().starts_with('.') {
                continue;
            }
            let Ok(t) = e.file_type() else { continue };
            if t.is_dir() {
                if deep && depth < 8 {
                    stack.push((e.path(), depth + 1));
                }
            } else {
                out.push(e.path());
            }
        }
    }
    out.sort();
    out
}

/// Matches for each wanted file (`old path`, its length in ms, 0 when unknown): the same name
/// first (case ignored), then the same name with another media extension, then a media file of
/// the same length (±40 ms, `length_ms` reads one; stills never). Several equal ones are all
/// kept; a folder where another file was found alone is preferred for the rest.
pub fn find(
    folder: &Path,
    deep: bool,
    wanted: &[(PathBuf, u64)],
    length_ms: &dyn Fn(&Path) -> Option<u64>,
) -> Vec<Found> {
    let files = walk(folder, deep);
    let mut by_name: HashMap<String, Vec<PathBuf>> = HashMap::new();
    let mut by_stem: HashMap<String, Vec<PathBuf>> = HashMap::new();
    for f in &files {
        by_name.entry(lower_name(f)).or_default().push(f.clone());
        if is_media_file(f) {
            by_stem.entry(lower_stem(f)).or_default().push(f.clone());
        }
    }
    let mut probed: HashMap<PathBuf, Option<u64>> = HashMap::new();
    let mut probes = 0usize;
    let mut out: Vec<Found> = wanted
        .iter()
        .map(|(old, duration)| {
            let mut found = by_name.get(&lower_name(old)).cloned().unwrap_or_default();
            if found.is_empty() {
                found = by_stem.get(&lower_stem(old)).cloned().unwrap_or_default();
            }
            if found.is_empty() && *duration > 0 && is_media_file(old) && !is_still(old) {
                for f in files.iter().filter(|f| is_media_file(f) && !is_still(f)) {
                    let at = match probed.get(f) {
                        Some(a) => *a,
                        None => {
                            let a = (probes < PROBE_LIMIT)
                                .then(|| {
                                    probes += 1;
                                    length_ms(f)
                                })
                                .flatten();
                            probed.insert(f.clone(), a);
                            a
                        }
                    };
                    if at.is_some_and(|d| d.abs_diff(*duration) <= 40) {
                        found.push(f.clone());
                    }
                }
            }
            (old.clone(), found)
        })
        .collect();
    // the folders where a file was found alone are tried first for the others
    let folders: Vec<PathBuf> =
        out.iter().filter(|(_, f)| f.len() == 1).filter_map(|(_, f)| f[0].parent().map(Path::to_path_buf)).collect();
    for (_, f) in out.iter_mut().filter(|(_, f)| f.len() > 1) {
        let near: Vec<PathBuf> =
            f.iter().filter(|p| p.parent().is_some_and(|d| folders.iter().any(|x| x == d))).cloned().collect();
        if !near.is_empty() {
            *f = near;
        }
    }
    out
}

fn is_still(p: &Path) -> bool {
    p.extension().is_some_and(|e| {
        matches!(
            e.to_string_lossy().to_lowercase().as_str(),
            "png" | "jpg" | "jpeg" | "heic" | "tif" | "tiff" | "gif" | "webp"
        )
    })
}
