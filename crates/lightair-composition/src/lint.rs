//! What's wrong with a composition, each problem with a rule id, a line and a message that says
//! how to fix it, so a person or an agent can fix the file from the message alone.
//!
//! The rules follow HyperFrames' lint and use its ids where a rule is the same (`video_missing_muted`,
//! `non_deterministic_code`…), with its severities, so a composition that passes HyperFrames'
//! lint passes here. Lightair's own rules: `unknown_start_reference`, `cyclic_start_reference`,
//! `start_reference_without_duration`, `invalid_data_start`, `negative_start`, `invalid_data_fps`,
//! `timeline_not_paused`, `css_infinite_animation`, `waapi_infinite_iterations`,
//! `remote_asset`, `undefined_css_variable`, `invalid_data_playback_rate`,
//! `invalid_data_media_start`, `invalid_data_fade`, `duplicate_id`, `cyclic_sub_composition`,
//! `unknown_variable_type`.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use crate::doc::Node;
use crate::read::{self, MAX_VOLUME, RATES, Reading, is_timed, media_src, problem};
use crate::text::{self, blank_css_comments, blank_js_comments, bracketed, find_code, line_in, skip_space};
use crate::{Error, Problem, Severity, index_of, read_html};

/// Every problem in the composition `html` (the file at `index`; assets and nested compositions
/// are checked beside it), nested compositions' files included (their [`Problem::file`] says
/// which). Sorted by file and line.
pub fn lint(html: &str, index: &Path) -> Vec<Problem> {
    let reading = read::read(html, index);
    let mut out = Vec::new();
    collect(&reading, None, &mut out);
    out.sort_by(|a, b| {
        (a.file.as_deref(), a.line, a.severity, a.rule).cmp(&(b.file.as_deref(), b.line, b.severity, b.rule))
    });
    out.dedup();
    out
}

/// [`lint`] for a composition folder (its `index.html`) or an HTML file.
pub fn lint_path(path: &Path) -> Result<Vec<Problem>, Error> {
    let index = index_of(path)?;
    let html = read_html(&index)?;
    Ok(lint(&html, &index))
}

fn collect(r: &Reading, file: Option<&str>, out: &mut Vec<Problem>) {
    let mut found = r.issues.clone();
    Linter { r, top: file.is_none(), out: &mut found }.run();
    out.extend(found.into_iter().map(|mut p| {
        p.file = file.map(String::from);
        p
    }));
    for (rel, nested) in &r.nested {
        collect(nested, Some(rel), out);
    }
}

/// A timeline created in a script.
struct Created {
    /// What it's assigned to (`tl`, `this.tl`), if anything.
    name: Option<String>,
    /// Registered as it's created: `window.__timelines.main = gsap.timeline(…)`.
    direct_key: Option<Option<String>>,
    paused: bool,
    /// Passed straight to a call or returned (a child of another timeline).
    nested: bool,
    line: usize,
}

/// `window.__timelines[key] = value`.
struct Registered {
    /// `None`: a computed key.
    key: Option<String>,
    value: String,
    line: usize,
}

struct Linter<'a> {
    r: &'a Reading,
    /// The file linted, not a nested one.
    top: bool,
    out: &'a mut Vec<Problem>,
}

impl Linter<'_> {
    fn push(&mut self, severity: Severity, rule: &'static str, node: &Node, message: String) {
        self.out.push(problem(severity, rule, node, message));
    }

    fn push_at(&mut self, severity: Severity, rule: &'static str, line: usize, element: Option<&str>, message: String) {
        self.out.push(Problem { severity, rule, message, line, element: element.map(String::from), file: None });
    }

    fn nodes(&self) -> &[Node] {
        &self.r.doc.nodes
    }

    /// Whether the root declares a finite length (infinite repeats are then cut there).
    fn bounded(&self) -> bool {
        self.r.comp.duration_declared
    }

    fn run(&mut self) {
        let timelines = self.timelines();
        self.root(&timelines);
        self.ids();
        self.timed();
        self.media();
        self.hosts();
        self.assets();
        self.scripts();
        self.styles();
        self.bindings();
    }

    fn root(&mut self, registered: &[Registered]) {
        let doc = &self.r.doc;
        let Some(ri) = self.r.root else {
            self.push_at(
                Severity::Error,
                "root_missing_composition_id",
                1,
                None,
                "No element has data-composition-id, so the file has no composition root. Wrap the composition in one element, usually <div id=\"root\" data-composition-id=\"main\" data-start=\"0\" data-width=\"1920\" data-height=\"1080\" data-duration=\"5\">, with every timed element inside it.".into(),
            );
            return;
        };
        let n = &doc.nodes[ri];
        let id = n.attr("data-composition-id").unwrap_or("").trim().to_string();
        if id.is_empty() {
            self.push(Severity::Error, "root_missing_composition_id", n, format!("The root {} has an empty data-composition-id. Give it a stable id (data-composition-id=\"main\"); its timeline is registered under the same key (window.__timelines[\"main\"]).", n.describe()));
        }
        let bad_size: Vec<String> = ["data-width", "data-height"]
            .iter()
            .filter(|a| n.attr(a).and_then(text::pixels).is_none())
            .map(|a| match n.attr(a) {
                Some(v) => format!("{a}=\"{}\"", v.trim()),
                None => format!("no {a}"),
            })
            .collect();
        if !bad_size.is_empty() {
            self.push(Severity::Error, "root_missing_dimensions", n, format!("The root {} has {}: it needs data-width and data-height, whole numbers of pixels from 1 to 16384 (data-width=\"1920\" data-height=\"1080\"). Until then Lightair uses {}×{}.", n.describe(), bad_size.join(" and "), crate::DEFAULT_SIZE.0, crate::DEFAULT_SIZE.1));
        }
        if let Some(raw) = n.attr("data-fps")
            && text::frame_rate(raw).is_none()
        {
            self.push(Severity::Error, "invalid_data_fps", n, format!("The root {} has data-fps=\"{}\": write frames a second as a number from 1 to 240 (\"30\", \"60\", \"29.97\") or a fraction (\"30000/1001\"). Until then Lightair uses 30.", n.describe(), raw.trim()));
        }
        if self.r.sub {
            return; // a nested composition's window comes from its host
        }
        match n.attr("data-duration") {
            Some(raw) if text::seconds(raw).is_none_or(|d| d <= 0.0) => {
                self.push(Severity::Error, "invalid_data_duration", n, format!("The root {} has data-duration=\"{}\": the composition's length must be a number of seconds greater than 0, written plainly (data-duration=\"8\").", n.describe(), raw.trim()));
            }
            Some(_) => {}
            None => {
                let has_timeline = registered.iter().any(|r| r.key.as_deref().is_none_or(|k| k == id));
                if self.r.comp.duration_s > 0.0 || has_timeline {
                    let from = if self.r.comp.duration_s > 0.0 {
                        format!(
                            "taken from where its last timed element ends ({} s)",
                            text::format_seconds(self.r.comp.duration_s)
                        )
                    } else {
                        "taken from its timeline when the page runs".to_string()
                    };
                    self.push(Severity::Warning, "root_composition_duration_derived", n, format!("The root {} has no data-duration, so its length is {from}. Set data-duration on the root, in seconds: the length is then known before any script runs.", n.describe()));
                } else {
                    self.push(Severity::Error, "root_composition_missing_duration_source", n, format!("The root {} has no data-duration, and nothing else gives the composition a length (no timed element with a known duration, no registered timeline). Set data-duration=\"<seconds>\" on the root.", n.describe()));
                }
            }
        }
        if self.top && !doc.doctype && doc.find("html").is_none() && doc.find("body").is_none() {
            self.push_at(Severity::Error, "root_composition_missing_html_wrapper", 1, None, "The file is a fragment: no <!doctype html>, <html> or <body>. Wrap it in a full document: <!doctype html><html><head>…</head><body>…</body></html>, with the composition's root inside <body>.".into());
        }
    }

    fn ids(&mut self) {
        let mut seen: HashMap<String, usize> = HashMap::new();
        let mut comps: HashMap<String, usize> = HashMap::new();
        for i in 0..self.nodes().len() {
            let n = &self.r.doc.nodes[i];
            if let Some(id) = n.id() {
                if let Some(&first) = seen.get(id) {
                    let other = &self.r.doc.nodes[first];
                    let rule = if matches!(n.name.as_str(), "video" | "audio") {
                        "duplicate_media_id"
                    } else {
                        "duplicate_id"
                    };
                    self.push(Severity::Error, rule, n, format!("{} reuses id \"{id}\", already on {} (line {}). Ids must be unique in the composition: relative starts, the editor and the renderer find elements by id. Rename one.", n.describe(), other.describe(), other.line));
                } else {
                    seen.insert(id.to_string(), i);
                }
            }
            if let Some(cid) = n.attr("data-composition-id").map(str::trim).filter(|s| !s.is_empty()) {
                if let Some(&first) = comps.get(cid) {
                    let line = self.r.doc.nodes[first].line;
                    self.push(Severity::Error, "duplicate_composition_id", n, format!("{} has data-composition-id=\"{cid}\", already used on line {line}. Each composition in a file needs its own id (and its own key on window.__timelines)."
                    , n.describe()));
                } else {
                    comps.insert(cid.to_string(), i);
                }
            }
        }
    }

    fn timed(&mut self) {
        for i in 0..self.nodes().len() {
            let n = &self.r.doc.nodes[i];
            let media = matches!(n.name.as_str(), "video" | "audio");
            if is_timed(n) && Some(i) != self.r.root && n.id().is_none() {
                let (sev, rule) = if media {
                    (Severity::Error, "media_missing_id")
                } else {
                    (Severity::Warning, "studio_missing_editable_id")
                };
                self.push(sev, rule, n, format!("{} is timed (data-start=\"{}\") but has no id. Give it a unique, readable id (id=\"{}\"): {}relative starts, the editor's lanes and moving it in Lightair need one.", n.describe(), n.attr("data-start").unwrap_or("").trim(), if media { "music" } else { "headline" }, if media { "the renderer finds media by id, and " } else { "" }));
            }
            if let Some(raw) = n.attr("data-track-index")
                && text::whole(raw).is_none()
            {
                self.push(Severity::Error, "invalid_data_track_index", n, format!("{} has data-track-index=\"{}\": it must be a whole number (data-track-index=\"1\"), the editor lane it shows in.", n.describe(), raw.trim()));
            }
            if n.has("data-layer") {
                self.push(Severity::Error, "deprecated_data_layer", n, format!("{} uses data-layer, which is no longer read. Replace it with data-track-index=\"<lane>\" (paint order comes from CSS z-index).", n.describe()));
            }
            if n.has("data-end") {
                self.push(Severity::Error, "deprecated_data_end", n, format!("{} uses data-end, which is no longer read{}. Replace it with data-duration=\"<seconds>\" (end minus start).", n.describe(), if n.has("data-duration") { " and conflicts with its data-duration" } else { "" }));
            }
        }
    }

    fn media(&mut self) {
        for i in 0..self.nodes().len() {
            let n = &self.r.doc.nodes[i];
            if !matches!(n.name.as_str(), "video" | "audio") {
                continue;
            }
            let d = n.describe();
            let src = media_src(&self.r.doc, i);
            let timed = n.has("data-start");
            if n.self_closing {
                self.push(Severity::Error, "self_closing_media_tag", n, format!("{d} is written self-closing (<{} … />). HTML ignores the slash, so everything after it until </{}> ends up inside it. Write <{} …></{}>.", n.name, n.name, n.name, n.name));
            }
            if timed && src.is_none() {
                self.push(Severity::Error, "media_missing_src", n, format!("{d} has no src (on itself or a <source> child), so it has nothing to play. Add src=\"assets/<file>\"."));
            }
            if src.is_some() && !timed {
                self.push(Severity::Error, "media_missing_data_start", n, format!("{d} has a src but no data-start, so the renderer never places it. Add data-start=\"<seconds>\" (and data-duration if it shouldn't play to its file's end)."));
            }
            if n.name == "video" && timed {
                let declared = n.attr("data-has-audio").is_some_and(|v| v.trim().eq_ignore_ascii_case("true"));
                if !n.has("muted") && !declared {
                    self.push(Severity::Error, "video_missing_muted", n, format!("{d} says neither muted nor data-has-audio=\"true\". Add muted if its sound isn't wanted, or data-has-audio=\"true\" for Lightair to mix its sound."));
                } else if n.has("muted") && declared {
                    self.push(Severity::Error, "video_muted_with_declared_audio", n, format!("{d} is muted but declares data-has-audio=\"true\". Remove muted to hear it, or remove data-has-audio (use data-volume=\"0\" for silence that keeps the declaration)."));
                }
            }
            if let Some(raw) = n.attr("data-volume")
                && text::seconds(raw).is_none_or(|v| !(0.0..=MAX_VOLUME).contains(&v))
            {
                self.push(Severity::Warning, "media_invalid_data_volume", n, format!("{d} has data-volume=\"{}\": it's a linear gain from 0 (silent) to {MAX_VOLUME} (+12 dB), 1 unchanged. Divide a percentage by 100 (80% is 0.8). Out-of-range values are clamped.", raw.trim()));
            }
            if let Some(raw) = n.attr("data-playback-rate")
                && text::seconds(raw).is_none_or(|v| !(RATES.0..=RATES.1).contains(&v))
            {
                self.push(Severity::Warning, "invalid_data_playback_rate", n, format!("{d} has data-playback-rate=\"{}\": it's a speed from {} to {} (1 normal, 2 twice as fast). Out-of-range values are clamped.", raw.trim(), RATES.0, RATES.1));
            }
            for attr in ["data-media-start", "data-playback-start"] {
                if let Some(raw) = n.attr(attr)
                    && text::seconds(raw).is_none_or(|v| v < 0.0)
                {
                    self.push(Severity::Warning, "invalid_data_media_start", n, format!("{d} has {attr}=\"{}\": it's where in the file to start, in seconds, 0 or more (data-media-start=\"2.5\").", raw.trim()));
                }
            }
            for attr in ["data-fade-in", "data-fade-out"] {
                if let Some(raw) = n.attr(attr)
                    && text::seconds(raw).is_none_or(|v| v < 0.0)
                {
                    self.push(
                        Severity::Warning,
                        "invalid_data_fade",
                        n,
                        format!(
                            "{d} has {attr}=\"{}\": a fade's length is seconds, 0 or more ({attr}=\"0.5\").",
                            raw.trim()
                        ),
                    );
                }
            }
        }
    }

    fn hosts(&mut self) {
        for n in self.nodes().to_vec().iter() {
            if n.has("data-composition-src") && n.attr("data-composition-id").is_none_or(|v| v.trim().is_empty()) {
                self.push(Severity::Error, "host_missing_composition_id", n, format!("{} mounts a nested composition but has no data-composition-id. Add the id the nested file's root has (data-composition-id=\"<its id>\"); its timeline is registered under that key.", n.describe()));
            }
            if let Some(raw) = n.attr("data-variable-values") {
                let ok = serde_json::from_str::<serde_json::Value>(raw).is_ok_and(|v| v.is_object());
                if !ok {
                    self.push(Severity::Error, "invalid_variable_values_json", n, format!("{}'s data-variable-values isn't a JSON object. Write it like data-variable-values='{{\"title\":\"Pro\",\"accent\":\"#ff4d4f\"}}', in single quotes so the JSON's double quotes don't end it.", n.describe()));
                }
            }
        }
    }

    /// Checks one asset reference: network, outside the folder, or missing.
    fn asset(&mut self, url: &str, line: usize, node: Option<&Node>, what: &str) {
        let element = node.and_then(|n| n.id()).map(String::from);
        let Some(url) = Some(url.trim()).filter(|u| !u.is_empty()) else { return };
        if text::is_remote(url) {
            self.push_at(Severity::Warning, "remote_asset", line, element.as_deref(), format!("{what} loads \"{url}\" from the network. Renders must not depend on the network (it may be offline, slow, or serve a different file), so the result can differ from the preview. Download the file into the composition's folder (assets/…) and use a relative path."));
            return;
        }
        if !text::is_local_file(url) {
            return;
        }
        let rel = text::local_path(url);
        if text::escapes(&rel) {
            self.push_at(Severity::Error, "invalid_parent_traversal_in_asset_path", line, element.as_deref(), format!("{what} uses \"{url}\", which climbs out of the composition's folder with ../. A composition carries its files with it: copy the file into the folder and use a path inside it."));
            return;
        }
        if let Some(folder) = self.r.folder.as_ref().filter(|f| f.is_dir())
            && !rel.is_empty()
            && !folder.join(&rel).exists()
        {
            self.push_at(Severity::Error, "missing_local_asset", line, element.as_deref(), format!("{what} uses \"{url}\", but there's no such file in the composition's folder (paths are relative to the folder that holds index.html). Add the file or fix the path."));
        }
    }

    fn assets(&mut self) {
        let nodes = self.nodes().to_vec();
        for n in &nodes {
            let d = n.describe();
            let mut refs: Vec<(&str, &str)> = Vec::new();
            for attr in ["src", "poster"] {
                if let Some(v) = n.attr(attr) {
                    refs.push((attr, v));
                }
            }
            let linked = match n.name.as_str() {
                "link" => n.attr("rel").is_some_and(|r| {
                    let r = r.to_ascii_lowercase();
                    ["stylesheet", "preload", "modulepreload", "icon", "manifest"].iter().any(|k| r.contains(k))
                }),
                "image" | "use" | "feimage" => true,
                _ => false,
            };
            if linked {
                for attr in ["href", "xlink:href"] {
                    if let Some(v) = n.attr(attr) {
                        refs.push((attr, v));
                    }
                }
            }
            if let Some(v) = n.attr("data-composition-src")
                && text::is_remote(v)
            {
                refs.push(("data-composition-src", v));
            }
            for (attr, v) in refs {
                self.asset(v, n.line, Some(n), &format!("{d}'s {attr}"));
            }
            // CSS: <style> text and style attributes
            let (css, first_line) = if n.name == "style" {
                (n.text.as_str(), n.text_line)
            } else if let Some(s) = n.attr("style") {
                (s, n.line)
            } else {
                continue;
            };
            let css = blank_css_comments(css);
            for (at, url) in css_urls(&css) {
                self.asset(&url, line_in(&css, at, first_line), Some(n), &format!("CSS in {d}"));
            }
        }
    }

    /// Inline scripts' text with comments blanked, and the line each starts on.
    fn script_texts(&self) -> Vec<(String, usize, usize)> {
        self.nodes()
            .iter()
            .enumerate()
            .filter(|(_, n)| {
                n.name == "script"
                    && !n.has("src")
                    && n.attr("type").is_none_or(|t| {
                        let t = t.trim().to_ascii_lowercase();
                        t.is_empty() || t == "module" || t.ends_with("javascript") || t.ends_with("ecmascript")
                    })
            })
            .map(|(i, n)| (blank_js_comments(&n.text), n.text_line, i))
            .collect()
    }

    fn scripts(&mut self) {
        let bounded = self.bounded();
        for (js, first, i) in self.script_texts() {
            let node = self.r.doc.nodes[i].clone();
            let at = |off: usize| line_in(&js, off, first);
            let id = node.id();
            let mut found: Vec<(Severity, &'static str, usize, String)> = Vec::new();
            for (needle, sev, what) in [
                (
                    "Math.random",
                    Severity::Error,
                    "Math.random() gives other values on every render (and in every page that renders frames in parallel)",
                ),
                ("Date.now", Severity::Error, "Date.now() reads the wall clock, not the composition's time"),
                ("gsap.utils.random", Severity::Error, "gsap.utils.random() gives other values on every render"),
                (
                    "performance.now",
                    Severity::Warning,
                    "performance.now() reads the wall clock (the renderer fakes it, but motion should come from the timeline)",
                ),
            ] {
                for off in find_global(&js, needle) {
                    found.push((sev, "non_deterministic_code", at(off), format!("The script uses {needle}: {what}, so frames differ between renders. Precompute the values (a fixed array, a seeded generator of your own with a constant seed) and drive motion from the paused timeline.")));
                }
            }
            for off in find_global(&js, "new Date") {
                let after = skip_space(js.as_bytes(), off + "new Date".len());
                let empty = js[after..].starts_with('(') && js[skip_space(js.as_bytes(), after + 1)..].starts_with(')');
                if empty || !js[after..].starts_with('(') {
                    found.push((Severity::Warning, "non_deterministic_code", at(off), "The script uses new Date() (the current date and time), which reads the wall clock: frames differ between renders. Use a fixed date (new Date(\"2026-01-01\")) or a variable.".into()));
                }
            }
            for name in ["setTimeout", "setInterval"] {
                for off in find_global(&js, name) {
                    found.push((Severity::Warning, "timer_in_composition", at(off), format!("The script uses {name}, which runs on the wall clock: motion timed with it isn't seekable and differs between renders. Put the motion on the paused GSAP timeline (or CSS/Web Animations); keep timers for setup while the page loads.")));
                }
            }
            for off in find_global(&js, "requestAnimationFrame") {
                found.push((Severity::Error, "requestanimationframe_in_composition", at(off), "The script uses requestAnimationFrame, which runs on the wall clock and drifts from the frames being captured. Animate on the paused GSAP timeline (tweens or timeline callbacks), or with CSS/Web Animations, which the renderer seeks.".into()));
            }
            for off in find_code(&js, ".play(") {
                found.push((Severity::Error, "imperative_media_control", at(off), "The script calls .play(). The renderer seeks every timeline and media element itself, frame by frame; playing one runs it on the wall clock. Remove the call: media timing comes from data-start, data-duration and data-media-start, and timelines stay paused on window.__timelines.".into()));
            }
            for off in assignments(&js, ".currentTime") {
                found.push((Severity::Error, "imperative_media_control", at(off), "The script sets .currentTime. The renderer seeks media itself; setting it fights the seek. Use data-media-start for where a file starts.".into()));
            }
            for off in key_value(&js, "repeat", "-1") {
                let sev = if bounded { Severity::Warning } else { Severity::Error };
                found.push((sev, "gsap_infinite_repeat", at(off), format!("A tween repeats forever (repeat: -1). {}Use a finite count (repeat: 3) so the timeline has an end.", if bounded { "The root's data-duration cuts it, but its timeline then has no length of its own. " } else { "The composition has no data-duration, so it would never end. " })));
            }
            for off in key_value(&js, "iterations", "Infinity") {
                let sev = if bounded { Severity::Warning } else { Severity::Error };
                found.push((
                    sev,
                    "waapi_infinite_iterations",
                    at(off),
                    format!(
                        "An animation repeats forever (iterations: Infinity). {}Use a finite number of iterations.",
                        if bounded {
                            "The root's data-duration cuts it there. "
                        } else {
                            "The composition has no data-duration, so it has no end. "
                        }
                    ),
                ));
            }
            for (sev, rule, line, message) in found {
                self.push_at(sev, rule, line, id, message);
            }
        }
        self.timeline_rules();
    }

    /// Registrations on `window.__timelines` in every inline script.
    fn timelines(&self) -> Vec<Registered> {
        let mut out = Vec::new();
        for (js, first, _) in self.script_texts() {
            let b = js.as_bytes();
            for off in find_code(&js, "__timelines").into_iter().chain(dotted(&js, "__timelines")) {
                let mut i = off + "__timelines".len();
                let key = if b.get(i) == Some(&b'.') {
                    let s = i + 1;
                    i = s;
                    while i < b.len() && text::is_ident(b[i]) {
                        i += 1;
                    }
                    Some(js[s..i].to_string())
                } else if b.get(i) == Some(&b'[') {
                    let Some((inner, end)) = bracketed(&js, i) else { continue };
                    i = end;
                    let inner = inner.trim();
                    let quoted = inner.len() >= 2
                        && (inner.starts_with('"') || inner.starts_with('\'') || inner.starts_with('`'))
                        && inner.ends_with(&inner[..1])
                        && !inner.contains("${");
                    if quoted { Some(inner[1..inner.len() - 1].to_string()) } else { None }
                } else {
                    continue; // the registry itself (`window.__timelines = window.__timelines || {}`)
                };
                let eq = skip_space(b, i);
                if b.get(eq) != Some(&b'=') || b.get(eq + 1) == Some(&b'=') {
                    continue;
                }
                let v = skip_space(b, eq + 1);
                let end = js[v..].find([';', '\n', ',', ')', '}']).map_or(js.len(), |p| v + p);
                out.push(Registered { key, value: js[v..end].trim().to_string(), line: line_in(&js, off, first) });
            }
        }
        out
    }

    fn timeline_rules(&mut self) {
        let registered = self.timelines();
        let scripts = self.script_texts();
        let mut created: Vec<Created> = Vec::new();
        for (js, first, _) in &scripts {
            for needle in ["gsap.timeline", "new TimelineMax", "new TimelineLite"] {
                for off in find_global(js, needle) {
                    let open = skip_space(js.as_bytes(), off + needle.len());
                    let args =
                        if js[open..].starts_with('(') { bracketed(js, open).map_or("", |(a, _)| a) } else { "" };
                    created.push(describe_creation(js, off, args, line_in(js, off, *first)));
                }
            }
        }
        let all_js: String = scripts.iter().map(|(js, _, _)| js.as_str()).collect::<Vec<_>>().join("\n");
        let root_id = self.r.comp.id.clone();
        let key_hint =
            if root_id.is_empty() { "<the composition's data-composition-id>".to_string() } else { root_id.clone() };
        for c in &created {
            let registered_as = match (&c.direct_key, &c.name) {
                (Some(_), _) => true,
                (None, Some(name)) => registered.iter().any(|r| r.value == *name),
                (None, None) => false,
            };
            let used = c.nested
                || c.name.as_ref().is_some_and(|name| {
                    has_call_arg(&all_js, ".add(", name)
                        || has_call_arg(&all_js, "return ", name)
                        || has_call_arg(&all_js, ".push(", name)
                });
            let label = c.name.clone().unwrap_or_else(|| "a timeline".into());
            if registered_as && !c.paused {
                self.push_at(Severity::Error, "timeline_not_paused", c.line, None, format!("{label} is registered on window.__timelines but created without {{ paused: true }}, so it plays by the wall clock as the page loads. Create it with gsap.timeline({{ paused: true }}): the renderer seeks it frame by frame."));
            } else if !registered_as && !used && c.name.is_some() {
                self.push_at(Severity::Error, "gsap_timeline_not_registered", c.line, None, format!("Timeline {label} is never registered on window.__timelines nor added to another timeline, so nothing seeks it. Register it after adding its tweens: window.__timelines[\"{key_hint}\"] = {label}; (the key is the composition's data-composition-id), created with {{ paused: true }}."));
            }
        }
        let comp_ids: HashSet<String> =
            self.nodes().iter().filter_map(|n| n.attr("data-composition-id").map(|v| v.trim().to_string())).collect();
        for r in &registered {
            if let Some(key) = &r.key
                && !comp_ids.contains(key)
            {
                let mut ids: Vec<&str> = comp_ids.iter().map(String::as_str).collect();
                ids.sort_unstable();
                self.push_at(Severity::Error, "timeline_id_mismatch", r.line, None, format!("A timeline is registered as window.__timelines[\"{key}\"], but no element has data-composition-id=\"{key}\" ({}). The key must be the data-composition-id of the composition it animates.", if ids.is_empty() { "there are none".to_string() } else { format!("the ids here: {}", ids.join(", ")) }));
            }
        }
        let computed = registered.iter().any(|r| r.key.is_none());
        for n in self.nodes().to_vec().iter() {
            let Some(cid) = n.attr("data-composition-id").map(str::trim).filter(|s| !s.is_empty()) else { continue };
            if n.has("data-composition-src") || n.has("data-no-timeline") || computed {
                continue;
            }
            if !registered.iter().any(|r| r.key.as_deref() == Some(cid)) {
                self.push(Severity::Warning, "missing_data_no_timeline", n, format!("{} registers no timeline (window.__timelines[\"{cid}\"]) and has no data-no-timeline. Lightair seeks its CSS and Web Animations anyway, but HyperFrames' renderer waits 45 s for a timeline on every render. If it animates with GSAP, register a paused timeline under \"{cid}\"; if not, add data-no-timeline to it.", n.describe()));
            }
        }
    }

    fn styles(&mut self) {
        let bounded = self.bounded();
        let declared: HashSet<String> = self.r.comp.variables.iter().map(|v| v.name.clone()).collect();
        let mut defined: HashSet<String> = HashSet::new();
        let mut uses: Vec<(String, usize, Option<String>)> = Vec::new();
        let nodes = self.nodes().to_vec();
        for n in &nodes {
            let (css, first) = if n.name == "style" {
                (n.text.as_str(), n.text_line)
            } else if let Some(s) = n.attr("style") {
                (s, n.line)
            } else {
                continue;
            };
            let css = blank_css_comments(css);
            for (prop, value, off) in declarations(&css) {
                let line = line_in(&css, off, first);
                let prop = prop.to_ascii_lowercase();
                let plain = prop.trim_start_matches("-webkit-");
                if let Some(name) = prop.strip_prefix("--") {
                    defined.insert(name.to_string());
                }
                if matches!(plain, "animation" | "animation-iteration-count") && has_word(&value, "infinite") {
                    let sev = if bounded { Severity::Warning } else { Severity::Error };
                    self.push_at(sev, "css_infinite_animation", line, n.id(), format!("CSS \"{prop}: {}\" repeats forever (infinite). {}Give it a finite animation-iteration-count (3) so it has an end.", value.trim(), if bounded { "The root's data-duration cuts it there. " } else { "The composition has no data-duration, so it would never end. " }));
                }
                if matches!(plain, "transition" | "transition-duration")
                    && has_nonzero_time(&value)
                    && !value.trim().eq_ignore_ascii_case("none")
                {
                    self.push_at(Severity::Warning, "css_transition_used", line, n.id(), format!("CSS \"{prop}: {}\" runs on the browser's clock when a value changes, so it can't be seeked: a frame shows it half-way or not at all. Animate the change on the paused timeline (or a CSS animation) instead.", value.trim()));
                }
                for (name, fallback) in var_uses(&value) {
                    if !fallback {
                        uses.push((name, line, n.id().map(String::from)));
                    }
                }
            }
        }
        // custom properties set from scripts (style.setProperty("--x", …))
        for (js, _, _) in self.script_texts() {
            let b = js.as_bytes();
            let mut from = 0;
            while let Some(p) = js[from..].find("--") {
                let s = from + p + 2;
                let mut e = s;
                while e < b.len() && (text::is_ident(b[e]) || b[e] == b'-') {
                    e += 1;
                }
                if e > s {
                    defined.insert(js[s..e].to_string());
                }
                from = e.max(s);
            }
        }
        for (name, line, element) in uses {
            if !declared.contains(&name) && !defined.contains(&name) {
                self.push_at(Severity::Warning, "undefined_css_variable", line, element.as_deref(), format!("CSS uses var(--{name}), but no variable \"{name}\" is declared in data-composition-variables and no rule sets --{name}, so the property falls back to its initial value. Declare it ({{\"id\":\"{name}\",\"type\":\"color\",\"label\":\"…\",\"default\":\"…\"}}), set --{name} in CSS, or give a fallback: var(--{name}, <value>)."));
            }
        }
    }

    fn bindings(&mut self) {
        let declared: HashSet<String> = self.r.comp.variables.iter().map(|v| v.name.clone()).collect();
        for n in self.nodes().to_vec().iter() {
            for (attr, value) in &n.attrs {
                if !attr.starts_with("data-var-") {
                    continue;
                }
                let name = value.trim();
                if !declared.contains(name) {
                    self.push(Severity::Warning, "unknown_variable_binding", n, format!("{} binds variable \"{name}\" ({attr}), but data-composition-variables doesn't declare it, so it keeps what the markup says. Declare it on <html> (or the root): {{\"id\":\"{name}\",\"type\":\"string\",\"label\":\"…\",\"default\":\"…\"}}.", n.describe()));
                }
                if attr == "data-var-src" && n.attr("src").is_none_or(|s| s.trim().is_empty()) && n.name != "source" {
                    self.push(Severity::Warning, "media_variable_src_no_fallback", n, format!("{} takes its file from variable \"{name}\" (data-var-src) but has no src of its own to show when no value is given. Add src=\"<a placeholder file>\".", n.describe()));
                }
            }
        }
    }
}

/// Occurrences of a global (`Math.random`, `setTimeout`) as code: on its own, or after
/// `window.`, `globalThis.` or `self.`.
fn find_global(js: &str, name: &str) -> Vec<usize> {
    let b = js.as_bytes();
    let mut out = find_code(js, name);
    for prefix in ["window.", "globalThis.", "self."] {
        let whole = format!("{prefix}{name}");
        out.extend(find_code(js, &whole).into_iter().map(|p| p + prefix.len()));
    }
    out.retain(|&p| {
        let end = p + name.len();
        b.get(end).is_none_or(|&c| !text::is_ident(c))
    });
    out.sort_unstable();
    out.dedup();
    out
}

/// `x.__timelines` after a dot (`window.__timelines`): `find_code` skips those.
fn dotted(js: &str, name: &str) -> Vec<usize> {
    let b = js.as_bytes();
    let mut out = Vec::new();
    let mut from = 0;
    while let Some(p) = js[from..].find(name) {
        let at = from + p;
        if at > 0 && b[at - 1] == b'.' {
            out.push(at);
        }
        from = at + name.len();
    }
    out
}

/// Where `prop` is assigned (`x.currentTime = 3`, not `==`).
fn assignments(js: &str, prop: &str) -> Vec<usize> {
    let b = js.as_bytes();
    let mut out = Vec::new();
    let mut from = 0;
    while let Some(p) = js[from..].find(prop) {
        let at = from + p;
        let end = at + prop.len();
        from = end;
        if b.get(end).is_some_and(|&c| text::is_ident(c)) {
            continue;
        }
        let eq = skip_space(b, end);
        if b.get(eq) == Some(&b'=') && b.get(eq + 1) != Some(&b'=') {
            out.push(at);
        }
    }
    out
}

/// Where `key: value` is written (`repeat: -1`), the value not followed by a digit.
fn key_value(js: &str, key: &str, value: &str) -> Vec<usize> {
    let b = js.as_bytes();
    find_code(js, key)
        .into_iter()
        .filter(|&at| {
            let end = at + key.len();
            if b.get(end).is_some_and(|&c| text::is_ident(c)) {
                return false;
            }
            let mut i = end;
            if b.get(i) == Some(&b'"') || b.get(i) == Some(&b'\'') {
                i += 1;
            }
            let colon = skip_space(b, i);
            if b.get(colon) != Some(&b':') {
                return false;
            }
            let v = skip_space(b, colon + 1);
            js[v..].starts_with(value) && b.get(v + value.len()).is_none_or(|c| !c.is_ascii_alphanumeric())
        })
        .collect()
}

/// What a timeline creation at `off` is assigned to or passed to.
fn describe_creation(js: &str, off: usize, args: &str, line: usize) -> Created {
    let b = js.as_bytes();
    let paused = !key_value(args, "paused", "true").is_empty() || !key_value(args, "paused", "!0").is_empty();
    let mut i = off;
    while i > 0 && b[i - 1].is_ascii_whitespace() {
        i -= 1;
    }
    let mut c = Created { name: None, direct_key: None, paused, nested: false, line };
    if i == 0 {
        return c;
    }
    match b[i - 1] {
        b'=' if i < 2 || !matches!(b[i - 2], b'=' | b'!' | b'<' | b'>') => {
            let mut j = i - 1;
            while j > 0 && b[j - 1].is_ascii_whitespace() {
                j -= 1;
            }
            let end = j;
            while j > 0 && (text::is_ident(b[j - 1]) || matches!(b[j - 1], b'.' | b'[' | b']' | b'"' | b'\'' | b'-')) {
                j -= 1;
            }
            let lhs = js[j..end].trim();
            if let Some(p) = lhs.find("__timelines") {
                let rest = &lhs[p + "__timelines".len()..];
                let key = rest.strip_prefix('.').map(String::from).or_else(|| {
                    rest.strip_prefix('[')
                        .and_then(|r| r.strip_suffix(']'))
                        .map(|k| k.trim_matches(['"', '\'']).to_string())
                });
                c.direct_key = Some(key);
            } else if !lhs.is_empty() {
                c.name = Some(lhs.to_string());
            }
        }
        b'(' | b',' | b':' | b'[' => c.nested = true,
        _ => {
            if js[..i].ends_with("return") {
                c.nested = true;
            }
        }
    }
    c
}

/// Whether `name` follows `call` (`.add(`, `return `) as a whole word.
fn has_call_arg(js: &str, call: &str, name: &str) -> bool {
    let b = js.as_bytes();
    let mut from = 0;
    while let Some(p) = js[from..].find(call) {
        let s = skip_space(b, from + p + call.len());
        from = from + p + call.len();
        if js[s..].starts_with(name) && b.get(s + name.len()).is_none_or(|&c| !text::is_ident(c) && c != b'.') {
            return true;
        }
    }
    false
}

/// Every `property: value` declaration in a stylesheet or a style attribute, with the
/// property's offset. Selectors (text before a `{`) are skipped.
fn declarations(css: &str) -> Vec<(String, String, usize)> {
    let b = css.as_bytes();
    let mut out = Vec::new();
    let mut start = 0;
    let mut i = 0;
    let mut paren = 0usize;
    while i <= b.len() {
        let c = b.get(i).copied();
        match c {
            Some(b'(') => paren += 1,
            Some(b')') => paren = paren.saturating_sub(1),
            Some(q @ (b'"' | b'\'')) => {
                i += 1;
                while i < b.len() && b[i] != q {
                    if b[i] == b'\\' {
                        i += 1;
                    }
                    i += 1;
                }
            }
            _ => {}
        }
        let ends = match c {
            None => true,
            Some(b';') | Some(b'}') => paren == 0,
            Some(b'{') => {
                start = i + 1; // what came before was a selector or an at-rule's prelude
                false
            }
            _ => false,
        };
        if ends {
            let seg = &css[start..i.min(css.len())];
            if let Some(colon) = seg.find(':') {
                let prop = seg[..colon].trim();
                if !prop.is_empty() && prop.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_') {
                    let lead = seg.len() - seg.trim_start().len();
                    out.push((prop.to_string(), seg[colon + 1..].to_string(), start + lead));
                }
            }
            start = i + 1;
        }
        i += 1;
    }
    out
}

/// `url(…)` and `@import "…"` in CSS, with their offsets.
fn css_urls(css: &str) -> Vec<(usize, String)> {
    let mut out = Vec::new();
    let lower = css.to_ascii_lowercase();
    let mut from = 0;
    while let Some(p) = lower[from..].find("url(") {
        let at = from + p;
        let s = at + 4;
        let end = css[s..].find(')').map_or(css.len(), |q| s + q);
        let url = css[s..end].trim().trim_matches(['"', '\'']).to_string();
        out.push((at, url));
        from = end;
    }
    let mut from = 0;
    while let Some(p) = lower[from..].find("@import") {
        let at = from + p;
        let s = skip_space(css.as_bytes(), at + 7);
        from = s;
        if let Some(q) = css[s..].chars().next().filter(|c| *c == '"' || *c == '\'') {
            let rest = &css[s + 1..];
            let url = rest[..rest.find(q).unwrap_or(rest.len())].to_string();
            out.push((at, url));
        }
    }
    out
}

/// `var(--name)` in a value: each name, and whether it has a fallback.
fn var_uses(value: &str) -> Vec<(String, bool)> {
    let b = value.as_bytes();
    let mut out = Vec::new();
    let mut from = 0;
    while let Some(p) = value[from..].find("var(") {
        let s = skip_space(b, from + p + 4);
        from = s;
        if !value[s..].starts_with("--") {
            continue;
        }
        let mut e = s + 2;
        while e < b.len() && (text::is_ident(b[e]) || b[e] == b'-') {
            e += 1;
        }
        let next = skip_space(b, e);
        out.push((value[s + 2..e].to_string(), b.get(next) == Some(&b',')));
        from = e;
    }
    out
}

fn has_word(value: &str, word: &str) -> bool {
    value.split(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_')).any(|w| w.eq_ignore_ascii_case(word))
}

/// Whether a value holds a time other than zero (`0.3s`, `200ms`).
fn has_nonzero_time(value: &str) -> bool {
    value.split(|c: char| c.is_whitespace() || c == ',').any(|w| {
        let w = w.trim().to_ascii_lowercase();
        let num = w.strip_suffix("ms").or_else(|| w.strip_suffix('s'));
        num.and_then(text::seconds).is_some_and(|v| v > 0.0)
    })
}
