//! Highlights from a stream recording (docs/plans/highlights.md): the moments worth keeping in a
//! long recording, found from what happened while it was made and from the recording itself.
//!
//! While the Studio records, it keeps a [`Log`] beside the recording
//! (`<recording>.lightair-moments.json`): the chat's activity and the program's level in each
//! second, and the markers set while live. The finder ([`peaks`], then [`find`]) turns that, the
//! recording's transcript and the keywords asked for into peaks of four kinds (chat spikes, loud
//! stretches, keywords, markers), merges peaks close together into moments, pads each with a
//! lead-in and a tail, and ranks them. A recording with no log still gives loud moments (its
//! sound read again, [`loudness_of_file`]) and keywords.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::media::MediaError;
use crate::speech::Word;

/// What the log's file name ends with, after the recording's own name without its extension.
pub const LOG_SUFFIX: &str = "lightair-moments.json";

/// The level written for silence (dB).
pub const FLOOR_DB: f32 = -70.0;

/// Where a recording's log is: beside it, "<name>.lightair-moments.json".
pub fn log_path(recording: &Path) -> PathBuf {
    let stem = recording.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    recording.with_file_name(format!("{stem}.{LOG_SUFFIX}"))
}

/// A marker set while the recording ran: when (ms from its start) and its name.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Mark {
    pub at_ms: u64,
    pub label: String,
}

/// What the Studio noted while a recording ran, a value per second of the recording (paused
/// time left out, as the file leaves it out).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Log {
    #[serde(default)]
    pub version: u32,
    /// When the recording started (Unix time, ms).
    #[serde(default)]
    pub started_ms: i64,
    /// Whether any chat was being read while it recorded (if not, `chat` says nothing).
    #[serde(default)]
    pub chat_read: bool,
    /// The chat's activity in each second: messages, paid messages and raids counting more.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub chat: Vec<u16>,
    /// The program's level in each second (dB of its mean power; [`FLOOR_DB`] for silence).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub loudness: Vec<f32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub markers: Vec<Mark>,
}

impl Log {
    pub fn new(started_ms: i64) -> Log {
        Log { version: 1, started_ms, ..Log::default() }
    }

    pub fn load(path: &Path) -> Option<Log> {
        serde_json::from_slice(&std::fs::read(path).ok()?).ok()
    }

    /// Writes it (whole: through a file beside it, renamed over the old one).
    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        let tmp = path.with_extension("json.part");
        std::fs::write(&tmp, serde_json::to_vec(self).map_err(std::io::Error::other)?)?;
        std::fs::rename(&tmp, path)
    }

    /// Adds what second `second` had: chat activity (added to what it has) and the level (the
    /// mean with what it has, when known). Seconds before it with nothing noted read as quiet.
    pub fn note(&mut self, second: usize, chat: u16, level_db: Option<f32>) {
        if self.chat.len() <= second {
            self.chat.resize(second + 1, 0);
        }
        self.chat[second] = self.chat[second].saturating_add(chat);
        if let Some(db) = level_db {
            if self.loudness.len() <= second {
                self.loudness.resize(second + 1, FLOOR_DB);
            }
            let had = self.loudness[second];
            self.loudness[second] = if had > FLOOR_DB {
                db_of((10f64.powf(had as f64 / 10.0) + 10f64.powf(db as f64 / 10.0)) / 2.0)
            } else {
                db.max(FLOOR_DB)
            };
        }
    }
}

/// The level (dB) of a mean power (a mean of squared samples).
pub fn db_of(mean_square: f64) -> f32 {
    if mean_square <= 1e-12 { FLOOR_DB } else { ((10.0 * mean_square.log10()) as f32).max(FLOOR_DB) }
}

/// A file's sound, a level per second (as the log keeps it), read through the media backend a
/// minute at a time. `go` hears how far it is (0 to 1) and stops it by answering `false`.
pub fn loudness_of_file(path: &Path, duration_ms: u64, go: &dyn Fn(f32) -> bool) -> Result<Vec<f32>, MediaError> {
    const RATE: u32 = 8_000;
    const CHUNK_S: u64 = 60;
    let seconds = duration_ms.div_ceil(1000);
    let mut out = Vec::with_capacity(seconds as usize);
    let mut from = 0;
    while from < seconds {
        if !go(from as f32 / seconds.max(1) as f32) {
            break;
        }
        let samples =
            crate::sound::decode_range(path, None, RATE, 1, from * RATE as u64, (CHUNK_S * RATE as u64) as usize)?;
        if samples.is_empty() {
            break;
        }
        for second in samples.chunks(RATE as usize) {
            let power = second.iter().map(|s| (*s as f64) * (*s as f64)).sum::<f64>() / second.len().max(1) as f64;
            out.push(db_of(power));
        }
        from += CHUNK_S;
    }
    Ok(out)
}

/// What a peak was found by.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// Messages per second well above the chat's usual.
    Chat,
    /// Sound well above the stream's usual level (laughing, shouting).
    Loud,
    /// A word or phrase asked for, said (from the transcript).
    Keyword,
    /// A marker set while live.
    Marker,
}

impl Kind {
    pub const ALL: [Kind; 4] = [Kind::Chat, Kind::Loud, Kind::Keyword, Kind::Marker];

    pub fn name(self) -> &'static str {
        match self {
            Kind::Chat => "Chat",
            Kind::Loud => "Loud",
            Kind::Keyword => "Keywords",
            Kind::Marker => "Markers",
        }
    }
}

/// What a peak saw.
#[derive(Debug, Clone, PartialEq)]
pub enum Detail {
    /// The chat ran this many times faster than usual.
    Chat {
        times: f32,
    },
    /// The sound was this many dB over the usual.
    Loud {
        over_db: f32,
    },
    Keyword(String),
    Marker(String),
}

/// One thing that happened, and how strongly it says "keep this" (0 to 1).
#[derive(Debug, Clone, PartialEq)]
pub struct Peak {
    pub at_ms: u64,
    pub strength: f32,
    pub kind: Kind,
    pub detail: Detail,
}

/// What the peaks are found in.
#[derive(Debug, Default, Clone, Copy)]
pub struct Sources<'a> {
    pub log: Option<&'a Log>,
    /// The level per second, when the log has none (read from the file).
    pub loudness: Option<&'a [f32]>,
    /// The recording's words (its time).
    pub words: &'a [Word],
    pub keywords: &'a [String],
    /// Markers known from elsewhere (the Library's), besides the log's.
    pub markers: &'a [Mark],
}

/// Every peak of every kind, in time order.
pub fn peaks(src: &Sources) -> Vec<Peak> {
    let mut out = Vec::new();
    if let Some(log) = src.log
        && log.chat_read
    {
        out.extend(chat_peaks(&log.chat));
    }
    let level = src.log.map(|l| l.loudness.as_slice()).filter(|l| !l.is_empty()).or(src.loudness);
    if let Some(level) = level {
        out.extend(loud_peaks(level));
    }
    out.extend(keyword_peaks(src.words, src.keywords));
    let mut marks: Vec<&Mark> = src.log.map(|l| l.markers.iter().collect()).unwrap_or_default();
    for m in src.markers {
        if !marks.iter().any(|k| k.at_ms.abs_diff(m.at_ms) < 1_000) {
            marks.push(m);
        }
    }
    out.extend(marks.into_iter().map(|m| Peak {
        at_ms: m.at_ms,
        strength: 0.85,
        kind: Kind::Marker,
        detail: Detail::Marker(m.label.clone()),
    }));
    out.sort_by_key(|p| p.at_ms);
    out
}

/// How far either side (seconds) the usual is taken from, and how often it's worked out.
const USUAL_SPAN_S: usize = 300;
const USUAL_EVERY_S: usize = 30;
/// Peaks of one kind closer than this (seconds) are one peak: the strongest.
const APART_S: usize = 20;

/// The usual value around each second: the median of the values within [`USUAL_SPAN_S`] either
/// side (those `counts` keeps), worked out every [`USUAL_EVERY_S`] seconds. `None` where none
/// count.
fn usual(values: &[f32], counts: impl Fn(f32) -> bool) -> Vec<Option<f32>> {
    let n = values.len();
    let mut at = Vec::with_capacity(n.div_ceil(USUAL_EVERY_S));
    let mut window = Vec::new();
    for c in (0..n).step_by(USUAL_EVERY_S) {
        window.clear();
        let (a, b) = (c.saturating_sub(USUAL_SPAN_S), (c + USUAL_SPAN_S).min(n));
        window.extend(values[a..b].iter().copied().filter(|v| counts(*v)));
        at.push(if window.is_empty() {
            None
        } else {
            let mid = window.len() / 2;
            window.select_nth_unstable_by(mid, |x, y| x.total_cmp(y));
            Some(window[mid])
        });
    }
    (0..n).map(|i| at[i / USUAL_EVERY_S]).collect()
}

/// The places where `score` is at least `min` and the highest within [`APART_S`] either side.
fn local_peaks(score: &[f32], min: f32) -> Vec<usize> {
    let mut out = Vec::new();
    for (i, s) in score.iter().enumerate() {
        if *s < min {
            continue;
        }
        let (a, b) = (i.saturating_sub(APART_S), (i + APART_S + 1).min(score.len()));
        // the first of equal highs
        if score[a..b].iter().enumerate().all(|(j, o)| *o < *s || (*o == *s && a + j >= i)) {
            out.push(i);
        }
    }
    out
}

fn chat_peaks(chat: &[u16]) -> Vec<Peak> {
    const WINDOW: usize = 10;
    if chat.iter().all(|c| *c == 0) {
        return Vec::new();
    }
    // messages in the ten seconds from each second
    let mut rate = Vec::with_capacity(chat.len());
    let mut sum: u32 = chat.iter().take(WINDOW).map(|c| *c as u32).sum();
    for i in 0..chat.len() {
        rate.push(sum as f32);
        sum -= chat[i] as u32;
        if let Some(c) = chat.get(i + WINDOW) {
            sum += *c as u32;
        }
    }
    let base = usual(&rate, |_| true);
    // (a quiet chat's few messages don't make a spike: a little added to both)
    let times: Vec<f32> = rate.iter().zip(&base).map(|(r, b)| (r + 1.0) / (b.unwrap_or(0.0) + 2.0)).collect();
    local_peaks(&times, 2.0)
        .into_iter()
        .filter(|i| rate[*i] >= 3.0)
        .map(|i| Peak {
            at_ms: i as u64 * 1000,
            strength: ((times[i] - 1.0) / 4.0).clamp(0.0, 1.0),
            kind: Kind::Chat,
            detail: Detail::Chat { times: times[i] },
        })
        .collect()
}

fn loud_peaks(level: &[f32]) -> Vec<Peak> {
    // short-term: the mean power of three seconds around each
    let power: Vec<f64> = level.iter().map(|db| 10f64.powf(*db as f64 / 10.0)).collect();
    let short: Vec<f32> = (0..level.len())
        .map(|i| {
            let (a, b) = (i.saturating_sub(1), (i + 2).min(level.len()));
            db_of(power[a..b].iter().sum::<f64>() / (b - a) as f64)
        })
        .collect();
    // the usual level of what isn't silence
    let base = usual(&short, |db| db > FLOOR_DB + 15.0);
    let over: Vec<f32> =
        short.iter().zip(&base).map(|(s, b)| if *s > -50.0 { b.map_or(0.0, |b| s - b) } else { 0.0 }).collect();
    local_peaks(&over, 4.0)
        .into_iter()
        .map(|i| Peak {
            at_ms: i as u64 * 1000,
            strength: ((over[i] - 2.0) / 8.0).clamp(0.0, 1.0),
            kind: Kind::Loud,
            detail: Detail::Loud { over_db: over[i] },
        })
        .collect()
}

/// A word as it's compared: lower case, without the punctuation around it.
fn plain(word: &str) -> String {
    word.trim_matches(|c: char| !c.is_alphanumeric() && c != '\'').to_lowercase().replace('’', "'")
}

fn keyword_peaks(words: &[Word], keywords: &[String]) -> Vec<Peak> {
    let said: Vec<String> = words.iter().map(|w| plain(&w.text)).collect();
    let mut out = Vec::new();
    for k in keywords {
        let want: Vec<String> = k.split_whitespace().map(plain).filter(|w| !w.is_empty()).collect();
        if want.is_empty() || want.len() > said.len() {
            continue;
        }
        for i in 0..=said.len() - want.len() {
            if said[i..i + want.len()] == want[..] {
                out.push(Peak {
                    at_ms: words[i].start_ms,
                    strength: 0.5,
                    kind: Kind::Keyword,
                    detail: Detail::Keyword(k.trim().to_string()),
                });
            }
        }
    }
    out
}

/// How moments are made of the peaks.
#[derive(Debug, Clone, PartialEq)]
pub struct Options {
    /// The kinds looked at ([`Kind::ALL`]'s order).
    pub kinds: [bool; 4],
    /// 0 to 1: how weak a moment may be and still count (the higher, the more are found).
    pub sensitivity: f32,
    /// Kept before the first peak and after the last (ms).
    pub lead_ms: u64,
    pub tail_ms: u64,
    /// Peaks closer than this are one moment (ms).
    pub merge_ms: u64,
    /// The longest a moment gets (ms).
    pub longest_ms: u64,
}

impl Default for Options {
    fn default() -> Options {
        Options {
            kinds: [true; 4],
            sensitivity: 0.6,
            lead_ms: 20_000,
            tail_ms: 10_000,
            merge_ms: 15_000,
            longest_ms: 60_000,
        }
    }
}

impl Options {
    pub fn looks_at(&self, kind: Kind) -> bool {
        self.kinds[Kind::ALL.iter().position(|k| *k == kind).unwrap_or(0)]
    }

    /// The strength a moment needs.
    pub fn threshold(&self) -> f32 {
        0.9 - 0.8 * self.sensitivity.clamp(0.0, 1.0)
    }
}

/// A stretch of the recording worth keeping.
#[derive(Debug, Clone, PartialEq)]
pub struct Moment {
    /// Its strongest peak.
    pub peak_ms: u64,
    pub in_ms: u64,
    pub out_ms: u64,
    /// 0 to 1: its peaks taken together.
    pub strength: f32,
    /// What found it, strongest first.
    pub kinds: Vec<Kind>,
    /// Why, in one line ("Chat ×6 · loud").
    pub reason: String,
}

impl Moment {
    pub fn len_ms(&self) -> u64 {
        self.out_ms - self.in_ms
    }
}

/// The moments in the peaks: those of the kinds looked at, close ones merged, padded, those
/// strong enough kept, strongest first.
pub fn find(peaks: &[Peak], o: &Options, duration_ms: u64) -> Vec<Moment> {
    let mut on: Vec<&Peak> = peaks.iter().filter(|p| o.looks_at(p.kind) && p.at_ms <= duration_ms.max(1)).collect();
    on.sort_by_key(|p| p.at_ms);
    let mut groups: Vec<Vec<&Peak>> = Vec::new();
    for p in on {
        match groups.last_mut() {
            Some(g) if p.at_ms - g.last().map_or(0, |l| l.at_ms) <= o.merge_ms => g.push(p),
            _ => groups.push(vec![p]),
        }
    }
    let threshold = o.threshold();
    let mut out: Vec<Moment> = groups
        .into_iter()
        .filter_map(|g| {
            let strength = 1.0 - g.iter().fold(1.0, |keep, p| keep * (1.0 - p.strength.clamp(0.0, 1.0)));
            if strength < threshold {
                return None;
            }
            let top = g.iter().max_by(|a, b| a.strength.total_cmp(&b.strength))?;
            let first = g.first()?.at_ms;
            let last = g.last()?.at_ms;
            let mut in_ms = first.saturating_sub(o.lead_ms);
            let mut out_ms = (last + o.tail_ms).min(duration_ms.max(last));
            if out_ms - in_ms > o.longest_ms {
                in_ms = in_ms.max(top.at_ms.saturating_sub(o.lead_ms));
                out_ms = out_ms.min(in_ms + o.longest_ms);
            }
            let (kinds, reason) = describe(&g);
            Some(Moment { peak_ms: top.at_ms, in_ms, out_ms, strength, kinds, reason })
        })
        .collect();
    out.sort_by(|a, b| b.strength.total_cmp(&a.strength).then(a.in_ms.cmp(&b.in_ms)));
    out.truncate(100);
    out
}

/// How many moments each kind finds by itself ([`Kind::ALL`]'s order).
pub fn counts(peaks: &[Peak], o: &Options, duration_ms: u64) -> [usize; 4] {
    let mut out = [0; 4];
    for (n, slot) in out.iter_mut().enumerate() {
        let mut alone = o.clone();
        alone.kinds = [false; 4];
        alone.kinds[n] = true;
        *slot = find(peaks, &alone, duration_ms).len();
    }
    out
}

/// What found a moment (strongest kind first) and the line saying why.
fn describe(group: &[&Peak]) -> (Vec<Kind>, String) {
    let mut kinds: Vec<(Kind, f32)> = Vec::new();
    for p in group {
        match kinds.iter_mut().find(|(k, _)| *k == p.kind) {
            Some((_, s)) => *s = s.max(p.strength),
            None => kinds.push((p.kind, p.strength)),
        }
    }
    kinds.sort_by(|a, b| b.1.total_cmp(&a.1));
    let alone = kinds.len() == 1;
    let parts: Vec<String> = kinds
        .iter()
        .map(|(kind, _)| {
            let of = group.iter().filter(|p| p.kind == *kind);
            match kind {
                Kind::Chat => {
                    let times =
                        of.map(|p| if let Detail::Chat { times } = p.detail { times } else { 0.0 }).fold(0.0, f32::max);
                    format!("Chat ×{}", times.round().max(2.0) as u32)
                }
                Kind::Loud => {
                    let db = of
                        .map(|p| if let Detail::Loud { over_db } = p.detail { over_db } else { 0.0 })
                        .fold(0.0, f32::max);
                    if alone { format!("Loud, {} dB over your average", db.round() as i32) } else { "Loud".to_string() }
                }
                Kind::Keyword => {
                    let mut said: Vec<(String, usize)> = Vec::new();
                    for p in of {
                        if let Detail::Keyword(k) = &p.detail {
                            match said.iter_mut().find(|(w, _)| w.eq_ignore_ascii_case(k)) {
                                Some((_, n)) => *n += 1,
                                None => said.push((k.clone(), 1)),
                            }
                        }
                    }
                    said.iter()
                        .map(|(w, n)| if *n > 1 { format!("“{w}” ×{n}") } else { format!("“{w}”") })
                        .collect::<Vec<_>>()
                        .join(", ")
                }
                Kind::Marker => {
                    let names: Vec<String> = of
                        .filter_map(|p| if let Detail::Marker(m) = &p.detail { Some(format!("“{m}”")) } else { None })
                        .collect();
                    format!("Marker {}", names.join(", "))
                }
            }
        })
        .collect();
    // after the first, lower case ("Chat ×6 · loud")
    let line = parts
        .iter()
        .enumerate()
        .map(|(i, p)| if i == 0 { p.clone() } else { lower_first(p) })
        .collect::<Vec<_>>()
        .join(" · ");
    (kinds.into_iter().map(|(k, _)| k).collect(), line)
}

fn lower_first(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_lowercase().chain(c).collect(),
        None => String::new(),
    }
}

/// `values` in `buckets` pieces, each its highest, scaled so the highest is 1 (for a strip
/// drawn over the whole recording). `floor` is taken as 0.
pub fn activity(values: &[f32], buckets: usize, floor: f32) -> Vec<f32> {
    if values.is_empty() || buckets == 0 {
        return vec![0.0; buckets];
    }
    let per = values.len() as f32 / buckets as f32;
    let raw: Vec<f32> = (0..buckets)
        .map(|b| {
            let (a, z) = ((b as f32 * per) as usize, (((b + 1) as f32 * per).ceil() as usize).min(values.len()));
            values[a.min(values.len() - 1)..z.max(a + 1).min(values.len())].iter().fold(floor, |m, v| m.max(*v)) - floor
        })
        .collect();
    let top = raw.iter().fold(0f32, |m, v| m.max(*v));
    if top <= 0.0 { raw.iter().map(|_| 0.0).collect() } else { raw.iter().map(|v| (v / top).max(0.0)).collect() }
}
