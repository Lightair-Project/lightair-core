//! A canvas's captions as subtitles: the text clips on its captions tracks (hidden ones too, so
//! captions can go out as subtitles without being drawn on the picture) over an export's range,
//! as SubRip or WebVTT, written beside the export or carried in it as a subtitle track.

use serde::{Deserialize, Serialize};

use crate::sequence::{Content, Sequence};

/// One subtitle: when it shows (ms from the export's start) and its words.
#[derive(Debug, Clone, PartialEq)]
pub struct Cue {
    pub start_ms: u64,
    pub end_ms: u64,
    pub text: String,
}

/// A subtitle file's format.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubtitleFile {
    /// SubRip (`.srt`): what most players and platforms take.
    Srt,
    /// WebVTT (`.vtt`): the web's.
    Vtt,
}

impl SubtitleFile {
    pub fn ext(self) -> &'static str {
        match self {
            SubtitleFile::Srt => "srt",
            SubtitleFile::Vtt => "vtt",
        }
    }
}

/// What an export does with the canvas's captions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SubtitleOut {
    /// A subtitle track in the file (MP4, MOV: `mov_text`; MKV: SubRip; WebM: WebVTT).
    #[serde(default)]
    pub embed: bool,
    /// A subtitle file beside it, named as it is.
    #[serde(default)]
    pub file: Option<SubtitleFile>,
}

impl SubtitleOut {
    pub fn is_off(&self) -> bool {
        !self.embed && self.file.is_none()
    }
}

/// The captions over `from_ms..to_ms`, timed from `from_ms`, in order (cut at the range's
/// edges; a line split over several clips stays one cue per clip).
pub fn cues(seq: &Sequence, (from_ms, to_ms): (u64, u64)) -> Vec<Cue> {
    let mut out: Vec<Cue> = seq
        .tracks
        .iter()
        .filter(|t| t.captions)
        .flat_map(|t| t.clips.iter())
        .filter_map(|c| {
            let Some(Content::Text(style)) = &c.content else { return None };
            let (a, b) = (c.start_ms.max(from_ms), c.end_ms().min(to_ms));
            let text = style.text.trim();
            (b > a && !text.is_empty()).then(|| Cue {
                start_ms: a - from_ms,
                end_ms: b - from_ms,
                text: text.to_string(),
            })
        })
        .collect();
    out.sort_by_key(|c| c.start_ms);
    out
}

fn stamp(ms: u64, sep: char) -> String {
    format!("{:02}:{:02}:{:02}{sep}{:03}", ms / 3_600_000, (ms / 60_000) % 60, (ms / 1000) % 60, ms % 1000)
}

/// Cues as SubRip.
pub fn srt(cues: &[Cue]) -> String {
    cues.iter()
        .enumerate()
        .map(|(n, c)| format!("{}\n{} --> {}\n{}\n", n + 1, stamp(c.start_ms, ','), stamp(c.end_ms, ','), c.text))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Cues as WebVTT.
pub fn vtt(cues: &[Cue]) -> String {
    let mut s = String::from("WEBVTT\n\n");
    for c in cues {
        // a cue's text can't hold an empty line or "-->"
        let text = c.text.replace("-->", "→").lines().filter(|l| !l.trim().is_empty()).collect::<Vec<_>>().join("\n");
        s.push_str(&format!("{} --> {}\n{}\n\n", stamp(c.start_ms, '.'), stamp(c.end_ms, '.'), text));
    }
    s
}

/// The cues of an SRT or WebVTT file. The timing line `start --> end` (`,` or `.` before the
/// milliseconds, `mm:ss.mmm` allowed) opens each cue; its text is the lines under it with basic
/// tags (`<i>`, `<v Name>`) and the common entities taken out, on one line. WEBVTT headers, NOTE,
/// STYLE and REGION blocks, and cues with no text or no length, are skipped.
pub fn parse(text: &str) -> Vec<Cue> {
    let text = text.trim_start_matches('\u{feff}').replace("\r\n", "\n").replace('\r', "\n");
    let mut cues = Vec::new();
    for block in text.split("\n\n") {
        let lines: Vec<&str> = block.lines().collect();
        let Some(at) = lines.iter().position(|l| l.contains("-->")) else { continue };
        // a header, note, style or region block never has a timing line of its own
        let Some((a, b)) = lines[at].split_once("-->") else { continue };
        let (Some(start), Some(end)) = (caption_time(a), caption_time(b.split_whitespace().next().unwrap_or("")))
        else {
            continue;
        };
        let words =
            lines[at + 1..].iter().map(|l| caption_text(l)).filter(|l| !l.is_empty()).collect::<Vec<_>>().join(" ");
        if words.is_empty() || end <= start {
            continue;
        }
        cues.push(Cue { start_ms: start, end_ms: end, text: words });
    }
    cues
}

/// `hh:mm:ss,mmm`, `hh:mm:ss.mmm`, or `mm:ss.mmm`, in milliseconds.
fn caption_time(t: &str) -> Option<u64> {
    let t = t.trim();
    let (clock, frac) = match t.rfind([',', '.']) {
        Some(i) => (&t[..i], &t[i + 1..]),
        None => (t, "0"),
    };
    let mut ms = 0u64;
    let parts: Vec<&str> = clock.split(':').collect();
    if !(2..=3).contains(&parts.len()) {
        return None;
    }
    for p in &parts {
        ms = ms * 60 + p.parse::<u64>().ok()?;
    }
    // the fraction is read as thousandths: "5" is 500 ms, "500" is 500 ms
    let digits: String = frac.chars().take(3).collect();
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let frac: u64 = format!("{digits:0<3}").parse().ok()?;
    Some(ms * 1000 + frac)
}

/// A cue's line as shown: the tags taken out, the entities read, the spaces tidied.
fn caption_text(line: &str) -> String {
    let mut out = String::new();
    let mut in_tag = false;
    for c in line.chars() {
        match c {
            '<' => in_tag = true,
            '>' if in_tag => in_tag = false,
            _ if !in_tag => out.push(c),
            _ => {}
        }
    }
    let out = out.replace("&lt;", "<").replace("&gt;", ">").replace("&nbsp;", " ").replace("&amp;", "&");
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Cues in `format`.
pub fn write(cues: &[Cue], format: SubtitleFile) -> String {
    match format {
        SubtitleFile::Srt => srt(cues),
        SubtitleFile::Vtt => vtt(cues),
    }
}
