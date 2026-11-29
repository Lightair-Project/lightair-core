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

/// Cues in `format`.
pub fn write(cues: &[Cue], format: SubtitleFile) -> String {
    match format {
        SubtitleFile::Srt => srt(cues),
        SubtitleFile::Vtt => vtt(cues),
    }
}
