//! Reading a composition: its root, its timed elements with their starts resolved, its sound,
//! its variables, and the nested compositions it mounts. What's wrong on the way is kept as
//! [`Problem`]s for [`crate::lint`].

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::doc::{self, Doc, Node};
use crate::text;
use crate::{
    AudioElement, Composition, DEFAULT_FPS, DEFAULT_SIZE, Element, ElementKind, IMAGE_SECONDS, Problem, Severity,
    VariableDecl,
};

/// Rules whose problems leave the timeline unknown: [`crate::parse`] fails on them.
pub(crate) const FATAL: &[&str] =
    &["invalid_data_start", "unknown_start_reference", "cyclic_start_reference", "start_reference_without_duration"];

/// The loudest `data-volume` (+12 dB).
pub(crate) const MAX_VOLUME: f64 = 3.98;
/// `data-playback-rate`'s range.
pub(crate) const RATES: (f64, f64) = (0.1, 10.0);
/// Nested compositions deeper than this aren't read.
const MAX_DEPTH: usize = 8;

/// Variable types read without a warning: HyperFrames' and Lightair's names.
pub(crate) const VARIABLE_KINDS: &[&str] = &[
    "string", "number", "color", "boolean", "enum", "font", "image", "text", "colour", "select", "choice", "toggle",
    "media", "video", "audio",
];

/// A file read.
pub(crate) struct Reading {
    pub doc: Doc,
    /// The root element: the outermost with `data-composition-id`.
    pub root: Option<usize>,
    pub comp: Composition,
    /// Problems found while reading (timing, durations, variables, nested files).
    pub issues: Vec<Problem>,
    /// The nested composition files it mounts, by their path relative to the folder.
    pub nested: Vec<(String, Reading)>,
    /// The file is a nested composition (its root sits in a `<template>`).
    pub sub: bool,
    /// The composition's folder (assets and nested files are found from it).
    pub folder: Option<PathBuf>,
}

pub(crate) fn read(html: &str, index: &Path) -> Reading {
    let folder = index.parent().map(Path::to_path_buf);
    let mut visiting = vec![index.to_path_buf()];
    read_file(html, index, folder, 0, &mut visiting)
}

pub(crate) fn problem(severity: Severity, rule: &'static str, node: &Node, message: String) -> Problem {
    Problem { severity, rule, message, line: node.line, element: node.id().map(String::from), file: None }
}

fn read_file(html: &str, index: &Path, folder: Option<PathBuf>, depth: usize, visiting: &mut Vec<PathBuf>) -> Reading {
    let doc = doc::parse(html);
    let root = find_root(&doc);
    let sub = root.is_some_and(|r| doc.in_template(r));
    let (out, mut issues, nested) = {
        let mut reader = Reader {
            doc: &doc,
            top: root,
            folder: folder.clone(),
            depth,
            visiting,
            issues: Vec::new(),
            nested: Vec::new(),
        };
        let out = reader.scope(root);
        (out, reader.issues, reader.nested)
    };
    let node = root.map(|r| &doc.nodes[r]);
    let attr = |name: &str| node.and_then(|n| n.attr(name));
    let declared = attr("data-duration").and_then(text::seconds).filter(|d| *d > 0.0);
    let variables = variables(&doc, root, &mut issues);
    let comp = Composition {
        id: attr("data-composition-id").unwrap_or("").trim().to_string(),
        width: attr("data-width").and_then(text::pixels).unwrap_or(DEFAULT_SIZE.0),
        height: attr("data-height").and_then(text::pixels).unwrap_or(DEFAULT_SIZE.1),
        fps: attr("data-fps").and_then(text::frame_rate).unwrap_or(DEFAULT_FPS),
        duration_s: out.duration.unwrap_or(0.0),
        duration_declared: declared.is_some(),
        variables,
        elements: out.elements,
        audio: out.audio,
        index: index.to_path_buf(),
    };
    Reading { doc, root, comp, issues, nested, sub, folder }
}

/// The outermost element with `data-composition-id`, preferring one outside any `<template>` (a
/// nested composition's file wraps its root in one).
fn find_root(doc: &Doc) -> Option<usize> {
    let outer: Vec<usize> = (0..doc.nodes.len())
        .filter(|&i| doc.nodes[i].has("data-composition-id") && doc.scope_of(i).is_none())
        .collect();
    outer.iter().copied().find(|&i| !doc.in_template(i)).or(outer.first().copied())
}

/// Whether an element is on its composition's timeline.
pub(crate) fn is_timed(node: &Node) -> bool {
    node.has("data-start") || node.has("data-composition-src")
}

pub(crate) fn kind_of(node: &Node) -> ElementKind {
    if node.has("data-composition-src") || node.has("data-composition-id") {
        return ElementKind::Composition;
    }
    match node.name.as_str() {
        "video" => ElementKind::Video,
        "audio" => ElementKind::Audio,
        "img" => ElementKind::Image,
        _ => ElementKind::Clip,
    }
}

/// A `<video>`'s or `<audio>`'s file: its `src`, else its first `<source src>`.
pub(crate) fn media_src(doc: &Doc, i: usize) -> Option<String> {
    let own = doc.nodes[i].attr("src").map(str::trim).filter(|s| !s.is_empty());
    own.map(String::from).or_else(|| {
        doc.children(i).find_map(|c| {
            let n = &doc.nodes[c];
            (n.name == "source")
                .then(|| n.attr("src"))
                .flatten()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from)
        })
    })
}

/// Whether a media element's sound is Lightair's to mix.
fn has_sound(node: &Node) -> bool {
    match node.name.as_str() {
        "audio" => !node.has("muted"),
        "video" => {
            !node.has("muted") && node.attr("data-has-audio").is_some_and(|v| v.trim().eq_ignore_ascii_case("true"))
        }
        _ => false,
    }
}

/// A `data-start` as written.
enum Expr {
    Seconds(f64),
    /// After the end of the element with this id, plus seconds (negative: before it).
    After(String, f64),
    /// Names an id no element here has.
    Unknown(String),
    Invalid,
}

fn parse_start(raw: &str, ids: &HashMap<String, usize>) -> Expr {
    let t = raw.trim();
    if let Some(v) = text::seconds(t) {
        return Expr::Seconds(v);
    }
    if ids.contains_key(t) {
        return Expr::After(t.to_string(), 0.0);
    }
    // `id + 2`, `id - 1`: the last `+`/`-` whose left side is an id here (ids may hold `-`)
    let mut unknown = None;
    for (at, c) in t.char_indices().rev().filter(|(_, c)| *c == '+' || *c == '-') {
        let (left, right) = (t[..at].trim(), t[at + 1..].trim());
        let Some(offset) = text::seconds(right).filter(|v| *v >= 0.0) else { continue };
        if left.is_empty() {
            continue;
        }
        let offset = if c == '-' { -offset } else { offset };
        if ids.contains_key(left) {
            return Expr::After(left.to_string(), offset);
        }
        if unknown.is_none() && t[..at].ends_with(char::is_whitespace) && !left.contains(char::is_whitespace) {
            unknown = Some(left.to_string());
        }
    }
    if let Some(id) = unknown {
        return Expr::Unknown(id);
    }
    if !t.is_empty() && !t.contains(char::is_whitespace) && !t.starts_with(|c: char| c.is_ascii_digit() || c == '.') {
        return Expr::Unknown(t.to_string());
    }
    Expr::Invalid
}

#[derive(Clone)]
enum Start {
    At(f64),
    /// Reported where it happens; elements after it are left unresolved.
    Failed,
}

enum Visit {
    New,
    Visiting,
    Done(Start),
}

struct Item {
    node: usize,
    id: String,
    kind: ElementKind,
    duration: Option<f64>,
    /// A nested composition's sound, on its own timeline.
    inner_audio: Vec<AudioElement>,
}

struct ScopeOut {
    elements: Vec<Element>,
    audio: Vec<AudioElement>,
    /// Declared, else derived from the elements; `None` when nothing says.
    duration: Option<f64>,
}

struct Reader<'a> {
    doc: &'a Doc,
    top: Option<usize>,
    folder: Option<PathBuf>,
    depth: usize,
    visiting: &'a mut Vec<PathBuf>,
    issues: Vec<Problem>,
    nested: Vec<(String, Reading)>,
}

impl Reader<'_> {
    fn issue(&mut self, severity: Severity, rule: &'static str, i: usize, message: String) {
        self.issues.push(problem(severity, rule, &self.doc.nodes[i], message));
    }

    /// The timeline of the composition `host` roots (`None`: a file without a root).
    fn scope(&mut self, host: Option<usize>) -> ScopeOut {
        let doc = self.doc;
        let members: Vec<usize> = (0..doc.nodes.len())
            .filter(|&i| {
                if Some(i) == host || !is_timed(&doc.nodes[i]) {
                    return false;
                }
                let s = doc.scope_of(i);
                s == host || (host == self.top && s.is_none())
            })
            .collect();

        let mut items = Vec::with_capacity(members.len());
        for &i in &members {
            let node = &doc.nodes[i];
            let kind = kind_of(node);
            let (nested_duration, inner_audio) =
                if kind == ElementKind::Composition { self.nested_of(i) } else { (None, Vec::new()) };
            let duration = self.duration_of(i, kind, nested_duration);
            items.push(Item { node: i, id: node.id().unwrap_or("").to_string(), kind, duration, inner_audio });
        }
        let mut ids = HashMap::new();
        for (k, item) in items.iter().enumerate() {
            if !item.id.is_empty() {
                ids.entry(item.id.clone()).or_insert(k);
            }
        }

        // starts, depth first, loops found on the way
        let exprs: Vec<Expr> = items
            .iter()
            .map(|it| match doc.nodes[it.node].attr("data-start") {
                Some(raw) => parse_start(raw, &ids),
                None => Expr::Seconds(0.0),
            })
            .collect();
        let mut visits: Vec<Visit> = items.iter().map(|_| Visit::New).collect();
        let mut starts = Vec::with_capacity(items.len());
        for k in 0..items.len() {
            let mut path = Vec::new();
            starts.push(self.start_of(k, &items, &ids, &exprs, &mut visits, &mut path));
        }

        let declared =
            host.and_then(|h| doc.nodes[h].attr("data-duration")).and_then(text::seconds).filter(|d| *d > 0.0);
        let derived = items
            .iter()
            .zip(&starts)
            .filter_map(|(it, s)| match (s, it.duration) {
                (Start::At(s), Some(d)) => Some(s + d),
                _ => None,
            })
            .fold(None, |m: Option<f64>, e| Some(m.map_or(e, |m| m.max(e))));
        let duration = declared.or(derived);

        let mut elements = Vec::new();
        let mut audio = Vec::new();
        for (it, start) in items.iter().zip(&starts) {
            let Start::At(start) = *start else { continue };
            let node = &doc.nodes[it.node];
            if let (Some(total), Some(d)) = (declared, it.duration)
                && start + d > total + 1e-6
            {
                let host_desc = host.map_or_else(String::new, |h| doc.nodes[h].describe());
                self.issue(
                    Severity::Warning,
                    "clip_ends_past_root_duration",
                    it.node,
                    format!(
                        "{} runs from {} s to {} s, past the end of its composition {host_desc} (data-duration=\"{}\"), so its last {} s never show. End it earlier (data-start/data-duration) or lengthen the composition's data-duration.",
                        node.describe(),
                        text::format_seconds(start),
                        text::format_seconds(start + d),
                        text::format_seconds(total),
                        text::format_seconds(start + d - total),
                    ),
                );
            }
            elements.push(Element {
                id: it.id.clone(),
                tag: node.name.clone(),
                start_s: start,
                duration_s: it.duration.unwrap_or_else(|| (duration.unwrap_or(start) - start).max(0.0)),
                duration_known: it.duration.is_some(),
                start: node.attr("data-start").unwrap_or("0").trim().to_string(),
                track: node.attr("data-track-index").and_then(text::whole).unwrap_or(0),
                kind: it.kind,
                src: node.attr("data-composition-src").or_else(|| node.attr("src")).map(String::from).or_else(|| {
                    matches!(it.kind, ElementKind::Video | ElementKind::Audio)
                        .then(|| media_src(doc, it.node))
                        .flatten()
                }),
                line: node.line,
            });
            match it.kind {
                ElementKind::Video | ElementKind::Audio if has_sound(node) => {
                    if let Some(a) = self.audio_of(it.node, &it.id, start, it.duration) {
                        audio.push(a);
                    }
                }
                ElementKind::Composition => {
                    let from = node
                        .attr("data-playback-start")
                        .or_else(|| node.attr("data-media-start"))
                        .and_then(text::seconds)
                        .unwrap_or(0.0)
                        .max(0.0);
                    audio.extend(place(&it.inner_audio, start, it.duration, from));
                }
                _ => {}
            }
        }
        // nothing sounds past the composition's declared end
        if let Some(total) = declared {
            audio.retain(|a| a.start_s < total);
            for a in &mut audio {
                let left = total - a.start_s;
                a.duration_s = Some(a.duration_s.map_or(left, |d| d.min(left)));
            }
        }
        ScopeOut { elements, audio, duration }
    }

    fn start_of(
        &mut self,
        k: usize,
        items: &[Item],
        ids: &HashMap<String, usize>,
        exprs: &[Expr],
        visits: &mut [Visit],
        path: &mut Vec<usize>,
    ) -> Start {
        match &visits[k] {
            Visit::Done(s) => return s.clone(),
            Visit::Visiting => {
                // a loop: report it once, on the element that closes it
                let from = path.iter().position(|&p| p == k).unwrap_or(0);
                let mut chain: Vec<&str> = path[from..].iter().map(|&p| items[p].id.as_str()).collect();
                chain.push(&items[k].id);
                let last = *path.last().unwrap_or(&k);
                let node = &self.doc.nodes[items[last].node];
                let message = format!(
                    "{} has data-start=\"{}\", which closes a loop of relative starts: {}. Each start waits for the one before it to end, so none can be placed. Give one of them a start in seconds (data-start=\"0\").",
                    node.describe(),
                    node.attr("data-start").unwrap_or("").trim(),
                    chain.join(" → "),
                );
                self.issue(Severity::Error, "cyclic_start_reference", items[last].node, message);
                return Start::Failed;
            }
            Visit::New => {}
        }
        visits[k] = Visit::Visiting;
        path.push(k);
        let node = &self.doc.nodes[items[k].node];
        let raw = node.attr("data-start").unwrap_or("").trim().to_string();
        let start = match &exprs[k] {
            Expr::Seconds(v) => Start::At(*v),
            Expr::After(id, offset) => {
                let j = ids[id];
                match self.start_of(j, items, ids, exprs, visits, path) {
                    Start::At(s) => match items[j].duration {
                        Some(d) => Start::At(s + d + offset),
                        None => {
                            let msg = format!(
                                "{} has data-start=\"{raw}\", which starts it after \"{id}\" ends, but \"{id}\"'s length isn't known ({} has no data-duration; a video or audio file's length isn't read from the file). Give \"{id}\" a data-duration in seconds, or give this element a start in seconds.",
                                node.describe(),
                                self.doc.nodes[items[j].node].describe(),
                            );
                            self.issue(Severity::Error, "start_reference_without_duration", items[k].node, msg);
                            Start::Failed
                        }
                    },
                    Start::Failed => Start::Failed,
                }
            }
            Expr::Unknown(id) => {
                let mut known: Vec<&str> = items.iter().map(|i| i.id.as_str()).filter(|i| !i.is_empty()).collect();
                known.truncate(12);
                let msg = format!(
                    "{} has data-start=\"{raw}\", which starts it after the element with id \"{id}\", but no timed element in this composition has that id (a relative start only sees its own composition). {}Use one of those ids, or a number of seconds (plain, without a unit: data-start=\"2.5\").",
                    node.describe(),
                    if known.is_empty() {
                        String::from("No element here has an id. ")
                    } else {
                        format!("The ids here: {}. ", known.join(", "))
                    },
                );
                self.issue(Severity::Error, "unknown_start_reference", items[k].node, msg);
                Start::Failed
            }
            Expr::Invalid => {
                let msg = format!(
                    "{} has data-start=\"{raw}\", which is neither seconds nor a relative start. Write seconds as a plain number (data-start=\"2.5\"), or start after another element ends: data-start=\"intro\", \"intro + 2\" or \"intro - 1\" (spaces around + and -).",
                    node.describe(),
                );
                self.issue(Severity::Error, "invalid_data_start", items[k].node, msg);
                Start::Failed
            }
        };
        let start = match start {
            Start::At(s) if s < 0.0 => {
                let msg = format!(
                    "{} starts at {} s (data-start=\"{raw}\"), before the composition starts: what falls before 0 never shows. Make its start 0 or later.",
                    node.describe(),
                    text::format_seconds(s),
                );
                self.issue(Severity::Error, "negative_start", items[k].node, msg);
                Start::At(0.0)
            }
            s => s,
        };
        path.pop();
        visits[k] = Visit::Done(start.clone());
        start
    }

    /// An element's own length, `None` when it isn't known.
    fn duration_of(&mut self, i: usize, kind: ElementKind, nested: Option<f64>) -> Option<f64> {
        let node = &self.doc.nodes[i];
        if let Some(raw) = node.attr("data-duration") {
            match text::seconds(raw) {
                Some(d) if d > 0.0 => return Some(d),
                _ => {
                    let msg = format!(
                        "{} has data-duration=\"{}\": it must be a number of seconds greater than 0, written plainly (data-duration=\"4\", no unit).",
                        node.describe(),
                        raw.trim(),
                    );
                    self.issue(Severity::Error, "invalid_data_duration", i, msg);
                }
            }
        } else if let Some(end) = node.attr("data-end").and_then(text::seconds) {
            // the old way: an end time (lint says to replace it)
            if let Some(start) = node.attr("data-start").and_then(text::seconds)
                && end > start
            {
                return Some(end - start);
            }
        }
        match kind {
            ElementKind::Image => Some(IMAGE_SECONDS),
            ElementKind::Video | ElementKind::Audio => None,
            ElementKind::Composition => {
                if !node.has("data-duration") {
                    let msg = format!(
                        "{} mounts a nested composition without data-duration. {}Set data-duration on it, in seconds: it's the window the nested composition shows in.",
                        node.describe(),
                        match nested {
                            Some(d) => format!(
                                "Lightair uses the nested composition's own length, {} s, but HyperFrames needs the attribute. ",
                                text::format_seconds(d)
                            ),
                            None => String::from("Its length isn't known, so it runs to the end of this composition. "),
                        },
                    );
                    self.issue(Severity::Warning, "timeline_element_missing_timing", i, msg);
                }
                nested
            }
            ElementKind::Clip => {
                if !node.has("data-duration") && !node.has("data-end") {
                    let msg = format!(
                        "{} has data-start but no data-duration, so it stays until the composition ends. Add data-duration=\"<seconds>\" (only images, video and audio may leave it out).",
                        node.describe(),
                    );
                    self.issue(Severity::Warning, "timeline_element_missing_timing", i, msg);
                }
                None
            }
        }
    }

    /// A nested composition's length and sound: read from its file (`data-composition-src`), or
    /// from its own elements here (inline).
    fn nested_of(&mut self, i: usize) -> (Option<f64>, Vec<AudioElement>) {
        let doc = self.doc;
        let node = &doc.nodes[i];
        let Some(src) = node.attr("data-composition-src") else {
            let out = self.scope(Some(i));
            return (out.duration, out.audio);
        };
        let Some(folder) = self.folder.clone() else { return (None, Vec::new()) };
        if !text::is_local_file(src) {
            return (None, Vec::new()); // lint: remote_asset
        }
        let rel = text::local_path(src);
        if text::escapes(&rel) {
            return (None, Vec::new()); // lint: invalid_parent_traversal_in_asset_path
        }
        let summary = |r: &Reading| {
            let d = (r.comp.duration_declared || r.comp.duration_s > 0.0).then_some(r.comp.duration_s);
            (d, r.comp.audio.clone())
        };
        if let Some((_, r)) = self.nested.iter().find(|(p, _)| *p == rel) {
            return summary(r);
        }
        let path = folder.join(&rel);
        if self.depth >= MAX_DEPTH || self.visiting.contains(&path) {
            let msg = format!(
                "{} mounts \"{src}\", which mounts this file again (directly or through others): nested compositions can't contain themselves. Remove the mount that closes the loop.",
                node.describe(),
            );
            self.issue(Severity::Error, "cyclic_sub_composition", i, msg);
            return (None, Vec::new());
        }
        let html = match std::fs::read(&path) {
            Ok(bytes) if !bytes.iter().all(u8::is_ascii_whitespace) => String::from_utf8_lossy(&bytes).into_owned(),
            Ok(_) => {
                let msg = format!(
                    "{} mounts \"{src}\", which is empty. Write the nested composition there (its markup in a <template>, with a root that has data-composition-id), or point data-composition-src at the right file.",
                    node.describe(),
                );
                self.issue(Severity::Error, "missing_or_empty_sub_composition", i, msg);
                return (None, Vec::new());
            }
            Err(_) => {
                let msg = format!(
                    "{} mounts \"{src}\", but there's no such file in the composition's folder (paths start from the folder that holds index.html). Create it or fix data-composition-src.",
                    node.describe(),
                );
                self.issue(Severity::Error, "missing_or_empty_sub_composition", i, msg);
                return (None, Vec::new());
            }
        };
        self.visiting.push(path.clone());
        let reading = read_file(&html, &path, Some(folder), self.depth + 1, self.visiting);
        self.visiting.pop();
        let out = summary(&reading);
        self.nested.push((rel, reading));
        out
    }

    fn audio_of(&self, i: usize, id: &str, start: f64, duration: Option<f64>) -> Option<AudioElement> {
        let node = &self.doc.nodes[i];
        let src = media_src(self.doc, i)?;
        if !text::is_local_file(&src) {
            return None; // lint: remote_asset
        }
        let rel = text::local_path(&src);
        let path = match &self.folder {
            Some(f) => f.join(&rel),
            None => PathBuf::from(&rel),
        };
        let num = |name: &str, default: f64| node.attr(name).and_then(text::seconds).unwrap_or(default);
        Some(AudioElement {
            id: id.to_string(),
            path,
            start_s: start,
            duration_s: duration,
            media_start_s: num("data-media-start", 0.0).max(0.0),
            rate: num("data-playback-rate", 1.0).clamp(RATES.0, RATES.1),
            volume: node
                .attr("data-volume")
                .map_or(1.0, |v| text::leading_number(v).unwrap_or(1.0))
                .clamp(0.0, MAX_VOLUME),
            fade_in_s: num("data-fade-in", 0.0).max(0.0),
            fade_out_s: num("data-fade-out", 0.0).max(0.0),
            looped: node.has("loop"),
            line: node.line,
        })
    }
}

/// A nested composition's sound placed on its host's timeline: shifted to the host's start,
/// from `from` seconds into the nested composition, and cut to the host's window.
fn place(inner: &[AudioElement], host_start: f64, host_duration: Option<f64>, from: f64) -> Vec<AudioElement> {
    inner
        .iter()
        .filter_map(|a| {
            let mut a = a.clone();
            let mut start = host_start + a.start_s - from;
            if start < host_start {
                let cut = host_start - start;
                if let Some(d) = a.duration_s {
                    if d <= cut {
                        return None;
                    }
                    a.duration_s = Some(d - cut);
                }
                a.media_start_s += cut * a.rate;
                a.fade_in_s = (a.fade_in_s - cut).max(0.0);
                start = host_start;
            }
            if let Some(hd) = host_duration {
                let end = host_start + hd;
                if start >= end {
                    return None;
                }
                let left = end - start;
                a.duration_s = Some(a.duration_s.map_or(left, |d| d.min(left)));
            }
            a.start_s = start;
            Some(a)
        })
        .collect()
}

/// The declared variables: `data-composition-variables` on `<html>`, else on the root.
fn variables(doc: &Doc, root: Option<usize>, issues: &mut Vec<Problem>) -> Vec<VariableDecl> {
    let Some((holder, raw)) = [doc.find("html"), root]
        .into_iter()
        .flatten()
        .find_map(|i| doc.nodes[i].attr("data-composition-variables").map(|v| (i, v)))
    else {
        return Vec::new();
    };
    let node = &doc.nodes[holder];
    let bad = |issues: &mut Vec<Problem>, message: String| {
        issues.push(problem(Severity::Error, "invalid_composition_variables_declaration", node, message));
    };
    const SHAPE: &str = "It must be a JSON array of declarations like [{\"id\":\"title\",\"type\":\"string\",\"label\":\"Title\",\"default\":\"Hello\"}], with the attribute in single quotes so the JSON's double quotes don't end it.";
    let value: serde_json::Value = match serde_json::from_str(raw) {
        Ok(v) => v,
        Err(e) => {
            bad(issues, format!("{}'s data-composition-variables isn't valid JSON ({e}). {SHAPE}", node.describe()));
            return Vec::new();
        }
    };
    let Some(list) = value.as_array() else {
        bad(issues, format!("{}'s data-composition-variables isn't a JSON array. {SHAPE}", node.describe()));
        return Vec::new();
    };
    let mut out: Vec<VariableDecl> = Vec::new();
    for (k, entry) in list.iter().enumerate() {
        let Some(obj) = entry.as_object() else {
            bad(issues, format!("Entry {} of data-composition-variables isn't an object. {SHAPE}", k + 1));
            continue;
        };
        let name =
            obj.get("id").or_else(|| obj.get("name")).and_then(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty());
        let Some(name) = name else {
            bad(
                issues,
                format!(
                    "Entry {} of data-composition-variables has no \"id\": every variable needs one, the name bindings use (data-var-text=\"<id>\", var(--<id>)).",
                    k + 1
                ),
            );
            continue;
        };
        if out.iter().any(|v| v.name == name) {
            bad(issues, format!("data-composition-variables declares \"{name}\" twice. Keep one declaration per id."));
            continue;
        }
        let kind =
            obj.get("type").or_else(|| obj.get("kind")).and_then(|v| v.as_str()).unwrap_or("string").trim().to_string();
        if !VARIABLE_KINDS.contains(&kind.to_ascii_lowercase().as_str()) {
            issues.push(problem(
                Severity::Warning,
                "unknown_variable_type",
                node,
                format!("Variable \"{name}\" has type \"{kind}\", which isn't one HyperFrames knows: string, number, color, boolean, enum, font or image (video and sound are \"string\", bound with data-var-src). It's treated as a string."),
            ));
        }
        let options: Vec<String> = obj
            .get("options")
            .or_else(|| obj.get("choices"))
            .or_else(|| obj.get("values"))
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|o| match o {
                        serde_json::Value::String(s) => Some(s.clone()),
                        serde_json::Value::Object(m) => {
                            m.get("value").map(|v| v.as_str().map_or_else(|| v.to_string(), String::from))
                        }
                        serde_json::Value::Null => None,
                        other => Some(other.to_string()),
                    })
                    .collect()
            })
            .unwrap_or_default();
        let default = obj.get("default").cloned().unwrap_or_else(|| match kind.to_ascii_lowercase().as_str() {
            "number" => serde_json::json!(0),
            "boolean" | "toggle" => serde_json::json!(false),
            "enum" | "select" | "choice" => serde_json::json!(options.first().cloned().unwrap_or_default()),
            _ => serde_json::json!(""),
        });
        out.push(VariableDecl {
            name: name.to_string(),
            label: obj
                .get("label")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(name)
                .to_string(),
            kind,
            default,
            options,
            description: obj.get("description").and_then(|v| v.as_str()).map(String::from),
        });
    }
    out
}
