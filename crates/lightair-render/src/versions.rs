//! An Editor project's versions and automatic backups (docs/plans/editor-media.md, E2-09): whole
//! copies of the project document kept beside it, in `<workspace>/edits/versions/<project id>/`
//! (a version holds the edit, not the media). Named versions are the person's; automatic ones
//! are taken while editing and trimmed to the most recent few. A copy identical to the one
//! before isn't kept twice. Restoring is [`load`]ing one; the caller first keeps the current
//! state as a [`Kind::BeforeRestore`] version, so nothing is lost.

use std::path::{Path, PathBuf};

use lightair_model::Id;

use crate::sequence::Project;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Saved by the person, with a name.
    Named,
    /// Taken while editing.
    Auto,
    /// The state kept just before a restore.
    BeforeRestore,
}

impl Kind {
    fn tag(self) -> char {
        match self {
            Kind::Named => 'n',
            Kind::Auto => 'a',
            Kind::BeforeRestore => 'r',
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Version {
    /// Its file's name (what [`load`] takes).
    pub file: String,
    pub kind: Kind,
    pub name: String,
    pub time_ms: i64,
}

pub fn dir(workspace: &Path, project: Id) -> PathBuf {
    Project::dir(workspace).join("versions").join(project.to_string())
}

fn hex(s: &str) -> String {
    s.bytes().take(120).map(|b| format!("{b:02x}")).collect()
}

fn unhex(s: &str) -> String {
    let bytes: Vec<u8> = (0..s.len() / 2).filter_map(|i| u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).ok()).collect();
    String::from_utf8_lossy(&bytes).into_owned()
}

fn parse(file: &str) -> Option<Version> {
    let stem = file.strip_suffix(".json")?;
    let mut it = stem.splitn(3, '-');
    let time_ms: i64 = it.next()?.parse().ok()?;
    let kind = match it.next()? {
        "n" => Kind::Named,
        "a" => Kind::Auto,
        "r" => Kind::BeforeRestore,
        _ => return None,
    };
    let name = unhex(it.next().unwrap_or(""));
    Some(Version { file: file.to_string(), kind, name, time_ms })
}

/// Every version of the project, newest first.
pub fn list(workspace: &Path, project: Id) -> Vec<Version> {
    let mut v: Vec<Version> = std::fs::read_dir(dir(workspace, project))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| parse(&e.file_name().to_string_lossy()))
        .collect();
    v.sort_by_key(|v| std::cmp::Reverse((v.time_ms, v.file.clone())));
    v
}

fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64)
}

/// Keeps the project as it is now. `None` when an automatic copy would be the same as the last.
pub fn save(workspace: &Path, project: &Project, kind: Kind, name: &str) -> std::io::Result<Option<Version>> {
    let folder = dir(workspace, project.id);
    std::fs::create_dir_all(&folder)?;
    let bytes = serde_json::to_vec(project).map_err(std::io::Error::other)?;
    if kind == Kind::Auto
        && let Some(last) = list(workspace, project.id).into_iter().next()
        && std::fs::read(folder.join(&last.file)).is_ok_and(|b| b == bytes)
    {
        return Ok(None);
    }
    let time_ms = now_ms();
    let file = format!("{time_ms:014}-{}-{}.json", kind.tag(), hex(name));
    let tmp = folder.join(format!("{file}.tmp"));
    std::fs::write(&tmp, &bytes)?;
    std::fs::rename(&tmp, folder.join(&file))?;
    Ok(Some(Version { file, kind, name: name.to_string(), time_ms }))
}

/// A version as a project.
pub fn load(workspace: &Path, project: Id, file: &str) -> std::io::Result<Project> {
    if file.contains('/') || file.contains('\\') {
        return Err(std::io::Error::other("not a version"));
    }
    serde_json::from_slice(&std::fs::read(dir(workspace, project).join(file))?).map_err(std::io::Error::other)
}

/// Keeps the newest `keep` automatic versions (and every named one).
pub fn trim(workspace: &Path, project: Id, keep: usize) {
    let folder = dir(workspace, project);
    for v in list(workspace, project).into_iter().filter(|v| v.kind != Kind::Named).skip(keep) {
        let _ = std::fs::remove_file(folder.join(&v.file));
    }
}
