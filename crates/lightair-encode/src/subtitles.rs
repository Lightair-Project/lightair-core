//! Subtitle cues and the sidecar files made from them: SubRip (`.srt`) and WebVTT (`.vtt`)
//! text. Cues for a subtitle track inside a file go through [`crate::Recorder::write_cue`].

use std::path::Path;

use crate::Error;

/// One subtitle: shown from `start_ns` to `end_ns` (nanoseconds from the start of the sound
/// and picture), as plain text (lines separated by `\n`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cue {
    pub start_ns: i64,
    pub end_ns: i64,
    pub text: String,
}

impl Cue {
    pub fn new(start_ns: i64, end_ns: i64, text: impl Into<String>) -> Cue {
        Cue { start_ns, end_ns, text: text.into() }
    }
}

/// `HH:MM:SS<sep>mmm` for `ns` (negative times are 0).
fn clock(ns: i64, sep: char) -> String {
    let ms = (ns.max(0) + 500_000) / 1_000_000;
    format!("{:02}:{:02}:{:02}{sep}{:03}", ms / 3_600_000, ms / 60_000 % 60, ms / 1000 % 60, ms % 1000)
}

/// The text with line breaks as `\n` and no blank line (which would end the cue).
fn tidy(text: &str) -> String {
    let unified = text.replace("\r\n", "\n").replace('\r', "\n");
    let mut lines: Vec<&str> = unified.split('\n').map(str::trim_end).collect();
    lines.retain(|l| !l.is_empty());
    lines.join("\n")
}

/// Cues in time order, empty ones left out.
fn ordered(cues: &[Cue]) -> Vec<&Cue> {
    let mut v: Vec<&Cue> = cues.iter().filter(|c| !tidy(&c.text).is_empty()).collect();
    v.sort_by_key(|c| (c.start_ns, c.end_ns));
    v
}

/// SubRip: numbered cues, `00:00:01,000 --> 00:00:03,500`, the text, a blank line.
pub fn srt(cues: &[Cue]) -> String {
    let mut out = String::new();
    for (i, c) in ordered(cues).into_iter().enumerate() {
        let end = c.end_ns.max(c.start_ns + 1_000_000);
        out.push_str(&format!("{}\n{} --> {}\n{}\n\n", i + 1, clock(c.start_ns, ','), clock(end, ','), tidy(&c.text)));
    }
    out
}

/// WebVTT: the `WEBVTT` header, then cues as `00:00:01.000 --> 00:00:03.500` and the text, with
/// `&` and `<` escaped as the format requires of text that isn't markup.
pub fn web_vtt(cues: &[Cue]) -> String {
    let mut out = String::from("WEBVTT\n\n");
    for c in ordered(cues) {
        let end = c.end_ns.max(c.start_ns + 1_000_000);
        let text = tidy(&c.text).replace('&', "&amp;").replace('<', "&lt;").replace("-->", "--&gt;");
        out.push_str(&format!("{} --> {}\n{}\n\n", clock(c.start_ns, '.'), clock(end, '.'), text));
    }
    out
}

/// Writes `cues` to `path` as SubRip (UTF-8).
pub fn write_srt(path: impl AsRef<Path>, cues: &[Cue]) -> Result<(), Error> {
    write(path.as_ref(), srt(cues))
}

/// Writes `cues` to `path` as WebVTT (UTF-8).
pub fn write_web_vtt(path: impl AsRef<Path>, cues: &[Cue]) -> Result<(), Error> {
    write(path.as_ref(), web_vtt(cues))
}

fn write(path: &Path, text: String) -> Result<(), Error> {
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(path, text)?;
    Ok(())
}
