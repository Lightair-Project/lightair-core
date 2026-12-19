//! Captions that highlight each word as it is spoken (docs/plans/word-captions.md): a caption
//! clip keeps its words' timings, and its look says how the word being said is drawn (a colour, a
//! box behind it, a larger size). The player and the export draw it the same way, from the time
//! alone, so what moves is only the change itself.

use serde::{Deserialize, Serialize};

use crate::sequence::Clip;

/// How a caption's spoken word is drawn. All off: the caption shows its words as they are.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct WordHighlight {
    /// The spoken word's colour (0xRRGGBB).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub colour: Option<u32>,
    /// A box behind the spoken word (0xRRGGBB); it slides to the next word.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub box_colour: Option<u32>,
    /// How much larger the spoken word grows (1.15 is 115 %).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scale: Option<f32>,
    /// The word is highlighted this long before it is heard.
    #[serde(default)]
    pub lead_ms: u32,
}

impl WordHighlight {
    /// Whether any way of showing the spoken word is on.
    pub fn on(&self) -> bool {
        self.colour.is_some() || self.box_colour.is_some() || self.scale.is_some()
    }
}

/// The eases between words last this long.
pub const EASE_MS: i64 = 120;

/// A gap shorter than this between two words is closed (the word stays lit until the next).
const CLOSE_GAP_MS: i64 = 300;

/// The word being said at one moment, and how far the change to it has come.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Active {
    /// The word (counted in the caption's words).
    pub idx: usize,
    /// The word just before, when the highlight is moving on from it.
    pub prev: Option<usize>,
    /// 0 at the word's start to 1 after the ease, in twelfths (so a picture is made once).
    pub step: u8,
}

impl Active {
    /// The ease's progress, 0 to 1.
    pub fn progress(&self) -> f32 {
        let p = self.step as f32 / 12.0;
        p * p * (3.0 - 2.0 * p)
    }
}

/// The words of `text`, as byte ranges.
pub fn word_ranges(text: &str) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut from: Option<usize> = None;
    for (i, c) in text.char_indices() {
        match (c.is_whitespace(), from) {
            (true, Some(a)) => {
                out.push((a, i));
                from = None;
            }
            (false, None) => from = Some(i),
            _ => {}
        }
    }
    if let Some(a) = from {
        out.push((a, text.len()));
    }
    out
}

/// The word spoken at `at` (ms from the caption's start, plus the look-ahead) among `words`
/// (start, end), if one is.
pub fn active_at(words: &[(i32, i32)], at: i64) -> Option<Active> {
    let end = |i: usize| -> i64 {
        let e = words[i].1 as i64;
        match words.get(i + 1) {
            Some(n) if (n.0 as i64) - e < CLOSE_GAP_MS && n.0 as i64 >= e => n.0 as i64,
            _ => e,
        }
    };
    let idx = (0..words.len()).rev().find(|&i| words[i].0 as i64 <= at && at < end(i))?;
    let start = words[idx].0 as i64;
    let prev = (idx > 0 && end(idx - 1) >= start).then_some(idx - 1);
    let step = (((at - start) as f32 / EASE_MS as f32).clamp(0.0, 1.0) * 12.0).round() as u8;
    Some(Active { idx, prev: prev.filter(|_| step < 12), step })
}

impl Clip {
    /// The spoken word at timeline time `t`, for a caption with timings and a highlight on.
    pub fn active_word(&self, t: u64) -> Option<Active> {
        if !self.highlight.on() || self.words.is_empty() {
            return None;
        }
        let at = t as i64 + self.highlight.lead_ms as i64 - self.start_ms as i64;
        let a = active_at(&self.words, at)?;
        let n = match &self.content {
            Some(crate::sequence::Content::Text(s)) => word_ranges(&s.text).len(),
            _ => 0,
        };
        (a.idx < n).then_some(a)
    }
}

/// For `skip_serializing_if`: no highlight.
pub fn is_off(h: &WordHighlight) -> bool {
    *h == WordHighlight::default()
}

/// A caption line (start, end, words) with each word's timing (start, end), in ms.
pub type TimedLine = (u64, u64, String, Vec<(u64, u64)>);
