//! A composition folder's fingerprint.

use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

/// A stable hash of a composition's files: SHA-256 over every file's path relative to `folder`
/// (with `/`, in sorted order) and its bytes, as lowercase hex. The same files give the same
/// hash on any machine; a change to any file's content or name, or a file added or removed,
/// changes it. Names starting with `.` (`.DS_Store`, `.git`, editors' files) are skipped, files
/// and folders alike. Symbolic links to files are read; links to folders aren't followed.
///
/// `folder` may also be a single file: then only that file is hashed.
pub fn hash(folder: &Path) -> io::Result<String> {
    let mut files = Vec::new();
    if fs::metadata(folder)?.is_dir() {
        walk(folder, folder, &mut files)?;
    } else {
        let name = folder.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        files.push((name, folder.to_path_buf()));
    }
    files.sort();
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 16];
    for (rel, path) in files {
        let mut f = fs::File::open(&path)?;
        let len = f.metadata()?.len();
        h.update((rel.len() as u64).to_le_bytes());
        h.update(rel.as_bytes());
        h.update(len.to_le_bytes());
        let mut read = 0u64;
        loop {
            let n = f.read(&mut buf)?;
            if n == 0 {
                break;
            }
            h.update(&buf[..n]);
            read += n as u64;
        }
        if read != len {
            return Err(io::Error::other(format!("{} changed while it was read", path.display())));
        }
    }
    Ok(h.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

fn walk(root: &Path, dir: &Path, out: &mut Vec<(String, PathBuf)>) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        if name.to_string_lossy().starts_with('.') {
            continue;
        }
        let path = entry.path();
        let kind = entry.file_type()?;
        if kind.is_dir() {
            walk(root, &path, out)?;
        } else if kind.is_file() || (kind.is_symlink() && fs::metadata(&path).is_ok_and(|m| m.is_file())) {
            let rel = path.strip_prefix(root).unwrap_or(&path);
            let rel: Vec<String> = rel.components().map(|c| c.as_os_str().to_string_lossy().into_owned()).collect();
            out.push((rel.join("/"), path));
        }
    }
    Ok(())
}
