//! AVFoundation as the second oracle for frame identity: a small Swift helper
//! (`avf_frames.swift`) is compiled with `swiftc` into the corpus cache on first use and asked
//! which frame the operating system shows at each time. macOS only; elsewhere, or with no
//! `swiftc`, it answers `None` and the rows say the oracle wasn't there.

use std::path::Path;

/// The presentation time (ms) of the frame AVFoundation shows at each time (ms), edit lists
/// applied, `None` for a time it couldn't answer.
#[cfg(target_os = "macos")]
pub fn frame_times_ms(file: &Path, at_ms: &[u64]) -> Option<Vec<Option<f64>>> {
    let tool = helper()?;
    let mut cmd = std::process::Command::new(tool);
    cmd.arg(file);
    cmd.args(at_ms.iter().map(|t| t.to_string()));
    let out = cmd.output().ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut res = Vec::new();
    for line in text.lines() {
        let (_, v) = line.split_once(' ')?;
        res.push(v.trim().parse::<f64>().ok());
    }
    (res.len() == at_ms.len()).then_some(res)
}

#[cfg(not(target_os = "macos"))]
pub fn frame_times_ms(_: &Path, _: &[u64]) -> Option<Vec<Option<f64>>> {
    None
}

/// The compiled helper's path, compiled now when missing or older than its source.
#[cfg(target_os = "macos")]
fn helper() -> Option<std::path::PathBuf> {
    static TOOL: std::sync::OnceLock<Option<std::path::PathBuf>> = std::sync::OnceLock::new();
    TOOL.get_or_init(|| {
        const SRC: &str = include_str!("avf_frames.swift");
        let dir = crate::corpus::dir();
        let (swift, bin) = (dir.join("avf_frames.swift"), dir.join("avf_frames"));
        if std::fs::read_to_string(&swift).ok().as_deref() != Some(SRC) {
            std::fs::write(&swift, SRC).ok()?;
            let _ = std::fs::remove_file(&bin);
        }
        if !bin.exists() {
            let ok = std::process::Command::new("swiftc")
                .args(["-O", "-o"])
                .arg(&bin)
                .arg(&swift)
                .stderr(std::process::Stdio::null())
                .status()
                .ok()?
                .success();
            if !ok {
                return None;
            }
        }
        Some(bin)
    })
    .clone()
}
