//! Web compositions: HTML pages that are clips, in HyperFrames' format
//! (<https://hyperframes.heygen.com/reference/html-schema>) with Lightair's additions.
//!
//! A composition is a folder with an `index.html`. Its root element carries
//! `data-composition-id`, `data-width`, `data-height` and `data-duration` (seconds); Lightair adds
//! `data-fps` (`30`, `29.97`, `30000/1001`). Inside it, timed elements carry `id`, `data-start`
//! (seconds, or relative to another element's end: `intro`, `intro + 2`, `intro - 1`),
//! `data-duration` and `data-track-index`; `<video>` and `<audio>` add `data-media-start`,
//! `data-playback-rate`, `data-volume`, `data-fade-in`, `data-fade-out`, `muted`,
//! `data-has-audio` and `loop`. A host element with `data-composition-src` nests another
//! composition file. Variables are declared as JSON in `data-composition-variables` (on `<html>`
//! or the root) and bound with `data-var-text`, `data-var-src` and CSS `var(--name)`.
//!
//! - [`open`] and [`parse`] read a composition: size, frame rate, length, timed elements, the
//!   sound Lightair mixes and the declared variables.
//! - [`lint`] and [`lint_path`] list what's wrong with a file, each [`Problem`] with a rule id,
//!   a line and a message that says how to fix it. The rules follow HyperFrames' lint (the same
//!   ids where a rule is the same), so a composition that passes there passes here.
//! - [`move_element`] rewrites one element's `data-start` and `data-duration` and keeps every
//!   other byte of the file.
//! - [`hash`] fingerprints a composition's folder (which bake matches it).
//!
//! Pure Rust and no other Lightair crate: the desktop, the render command and the phones (which
//! only show a composition's facts) all use it.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

mod doc;
mod hash;
mod lint;
mod read;
mod scan;
mod text;
mod write;

pub use hash::hash;
pub use lint::{lint, lint_path};
pub use write::move_element;

/// The size a composition has when its root doesn't say (`data-width`, `data-height`).
pub const DEFAULT_SIZE: (u32, u32) = (1920, 1080);
/// The frame rate a composition has when its root doesn't say (`data-fps`).
pub const DEFAULT_FPS: (u32, u32) = (30, 1);
/// How long an `<img>` without `data-duration` shows, in seconds.
pub const IMAGE_SECONDS: f64 = 3.0;

/// A composition's facts, read from its HTML.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Composition {
    /// The root's `data-composition-id` (empty when it has none).
    pub id: String,
    pub width: u32,
    pub height: u32,
    /// Frames a second, exact: (numerator, denominator), (30000, 1001) for 29.97.
    pub fps: (u32, u32),
    /// Its length in seconds: the root's `data-duration`, else where its last timed element of
    /// known length ends (0 when nothing says).
    pub duration_s: f64,
    /// Whether the root declares `data-duration`. When it doesn't, the runtime may learn the
    /// length from the page (a registered timeline's duration).
    pub duration_declared: bool,
    /// The variables it declares, in order.
    pub variables: Vec<VariableDecl>,
    /// Its timed elements (the root's own timeline; a nested composition is one element), in the
    /// file's order. Elements whose start can't be resolved are left out (see [`lint`]).
    pub elements: Vec<Element>,
    /// The sound Lightair mixes: `<audio>` elements, and `<video>` elements with
    /// `data-has-audio="true"`, not muted; those of nested compositions too, placed on this
    /// composition's timeline.
    pub audio: Vec<AudioElement>,
    /// The HTML file read.
    pub index: PathBuf,
}

/// What a timed element is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ElementKind {
    /// Any other element (text, shapes, a group).
    Clip,
    Video,
    Image,
    Audio,
    /// A nested composition: `data-composition-src`, or an inline element with its own
    /// `data-composition-id`.
    Composition,
}

/// A timed element: one with `data-start` (or a nested composition's host).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Element {
    /// Its `id` (empty when it has none: [`lint`] says so).
    pub id: String,
    /// The tag's name, lowercase.
    pub tag: String,
    /// When it starts, in seconds, relative starts resolved.
    pub start_s: f64,
    /// How long it lasts, in seconds. When [`Element::duration_known`] is false (a `<video>` or
    /// `<audio>` without `data-duration` plays its file's length, which only decoding tells), it
    /// runs to the composition's end.
    pub duration_s: f64,
    /// Whether `duration_s` is the element's own (`data-duration`, an image's 3 s, a nested
    /// composition's length) rather than "until the end".
    pub duration_known: bool,
    /// `data-start` as written (`"2"`, `"intro + 1"`).
    pub start: String,
    /// Its lane, `data-track-index` (0 when it has none). Display only: the page's CSS paints.
    pub track: i32,
    pub kind: ElementKind,
    /// `src`, or `data-composition-src` for a nested composition.
    pub src: Option<String>,
    /// 1-based line of its start tag.
    pub line: usize,
}

/// A declared variable: an entry of `data-composition-variables`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VariableDecl {
    /// Its id, as bindings name it (`data-var-text="title"`, `var(--title)`).
    pub name: String,
    /// What the editor shows (its id when it has no label).
    pub label: String,
    /// Its type as written: HyperFrames' `string`, `number`, `color`, `boolean`, `enum`, `font`,
    /// `image`, or Lightair's `text`, `colour`, `select`, `choice`, `toggle`, `media`, `video`,
    /// `audio`.
    pub kind: String,
    /// The value used when none is given.
    pub default: serde_json::Value,
    /// An `enum`/`select`'s choices (empty for other kinds).
    pub options: Vec<String>,
    /// What it's for, when the declaration says (`description`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// A sound Lightair mixes (the page itself is muted): an `<audio>`, or a `<video>` with sound.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AudioElement {
    /// The element's `id`.
    pub id: String,
    /// The file, resolved against the composition's folder.
    pub path: PathBuf,
    /// When it starts on the composition's timeline, in seconds.
    pub start_s: f64,
    /// How long it plays, in seconds. `None`: the file's length (or forever when looped, until
    /// the composition ends).
    pub duration_s: Option<f64>,
    /// Where in the file it starts (`data-media-start`), in seconds.
    pub media_start_s: f64,
    /// Speed (`data-playback-rate`, 0.1 to 10).
    pub rate: f64,
    /// Gain (`data-volume`): 1 is 0 dB, 0 silence, 3.98 at most (+12 dB).
    pub volume: f64,
    /// Linear fades at its start and end (`data-fade-in`, `data-fade-out`), in seconds.
    pub fade_in_s: f64,
    pub fade_out_s: f64,
    /// `loop`.
    pub looped: bool,
    /// 1-based line of its start tag (in its own file, for a nested composition's).
    pub line: usize,
}

/// How bad a [`Problem`] is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    /// The composition renders wrong, differently each time, or not at all.
    Error,
    /// It renders, but something is probably not what was meant, or it won't work everywhere.
    Warning,
}

/// Something [`lint`] found.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Problem {
    pub severity: Severity,
    /// The rule's id (`unknown_start_reference`, `video_missing_muted`…): HyperFrames' id where
    /// HyperFrames has the same rule.
    pub rule: &'static str,
    /// What's wrong and how to fix it, naming the element and the attribute.
    pub message: String,
    /// 1-based line in the file.
    pub line: usize,
    /// The element's `id`, when it has one.
    pub element: Option<String>,
    /// The file it's in, relative to the composition's folder, when it isn't the file linted (a
    /// nested composition's).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("can't read {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("{0} has no index.html: a composition folder needs one")]
    NoIndex(PathBuf),
    /// An element's start can't be resolved (unknown or cyclic reference, a reference to an
    /// element of unknown length, or not a number): the timeline isn't known. [`lint`] lists all.
    #[error("line {line}: {message}")]
    Start { element: String, line: usize, message: String },
    #[error("no element with id \"{0}\" in the file")]
    NoElement(String),
    #[error("{0}")]
    InvalidTime(String),
}

/// Reads the composition at `path`: a folder (its `index.html`) or an HTML file.
pub fn open(path: &Path) -> Result<Composition, Error> {
    let index = index_of(path)?;
    let html = read_html(&index)?;
    parse(&html, &index)
}

/// Reads a composition from its HTML. `index` is the file's path: assets and nested compositions
/// are found beside it (it needn't exist; then they aren't read).
///
/// Lenient: values out of range are clamped and missing ones take their defaults ([`lint`] says
/// which). It fails only when an element's start can't be resolved, as the timeline isn't known.
pub fn parse(html: &str, index: &Path) -> Result<Composition, Error> {
    let reading = read::read(html, index);
    if let Some(p) = reading.issues.iter().find(|p| read::FATAL.contains(&p.rule)) {
        return Err(Error::Start {
            element: p.element.clone().unwrap_or_default(),
            line: p.line,
            message: p.message.clone(),
        });
    }
    Ok(reading.comp)
}

/// The HTML file a path names: a folder's `index.html`, or the file itself.
pub(crate) fn index_of(path: &Path) -> Result<PathBuf, Error> {
    if path.is_dir() {
        let index = path.join("index.html");
        if index.is_file() { Ok(index) } else { Err(Error::NoIndex(path.to_path_buf())) }
    } else {
        Ok(path.to_path_buf())
    }
}

pub(crate) fn read_html(path: &Path) -> Result<String, Error> {
    let bytes = std::fs::read(path).map_err(|source| Error::Io { path: path.to_path_buf(), source })?;
    Ok(match String::from_utf8(bytes) {
        Ok(s) => s,
        Err(e) => String::from_utf8_lossy(e.as_bytes()).into_owned(),
    })
}
