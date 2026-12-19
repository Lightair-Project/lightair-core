//! Variables (docs/plans/editor-compositions.md §3.5): a project's named values, filled into its
//! clips. Text clips' words take `{{ name }}` (also `{{ vars.name }}`) with filters (`upper`,
//! `lower`, `trim`, `strip_at`, `default: …`), the subset of the automation templates that a
//! render needs (no `random`: a render is the same every time). A clip's properties bound to a
//! variable ([`Clip::bind`]) take its value. A composition clip's variables take its own values,
//! over the project's, over the composition's defaults.
//!
//! [`Project::resolved`](crate::sequence::Project::resolved) is a project with all of it filled
//! in; the renderer draws its sequence filled the same way ([`Resolved`]).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde_json::Value;

use crate::sequence::{Canvas, Clip, Content, Media, SeqRef, Sequence, Variable};

/// Values by variable name.
pub type Values = BTreeMap<String, Value>;

/// Every variable's value: `values` where given, its default otherwise. Values given for names
/// no variable declares are kept.
pub fn values_of(variables: &[Variable], values: &Values) -> Values {
    let mut out = values.clone();
    for v in variables {
        if !out.contains_key(&v.name) && !v.default.is_null() {
            out.insert(v.name.clone(), v.default.clone());
        }
    }
    out
}

/// A value as words: strings as they are, whole numbers without a point, nothing for null.
pub fn text_of(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        Value::Number(n) => match n.as_f64() {
            Some(f) if f.fract() == 0.0 && f.abs() < 1e15 => format!("{}", f as i64),
            _ => n.to_string(),
        },
        other => other.to_string(),
    }
}

/// A value as a number: a number, or a string that reads as one.
pub fn number_of(v: &Value) -> Option<f32> {
    match v {
        Value::Number(n) => n.as_f64().map(|f| f as f32),
        Value::String(s) => s.trim().parse::<f32>().ok(),
        Value::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
        _ => None,
    }
}

/// A value as a colour: 0xRRGGBB, and its opacity when it gives one. "#RGB", "#RRGGBB" and
/// "#RRGGBBAA" (the `#` optional), or a number 0xRRGGBB.
pub fn colour_of(v: &Value) -> Option<(u32, Option<f32>)> {
    match v {
        Value::Number(n) => n.as_u64().map(|c| ((c & 0xFF_FFFF) as u32, None)),
        Value::String(s) => {
            let h = s.trim().trim_start_matches('#');
            let hex = |s: &str| u32::from_str_radix(s, 16).ok();
            match h.len() {
                3 => {
                    let c = hex(h)?;
                    let (r, g, b) = ((c >> 8) & 15, (c >> 4) & 15, c & 15);
                    Some((((r * 17) << 16) | ((g * 17) << 8) | (b * 17), None))
                }
                6 => Some((hex(h)?, None)),
                8 => {
                    let c = hex(h)?;
                    Some((c >> 8, Some((c & 255) as f32 / 255.0)))
                }
                _ => None,
            }
        }
        _ => None,
    }
}

/// One `{{ … }}`'s words; `None` when it names nothing in `values` and has no default (left as
/// written).
fn expr(e: &str, values: &Values) -> Option<String> {
    let mut parts = e.split('|');
    let head = parts.next().unwrap_or("").trim();
    let name = head.strip_prefix("vars.").unwrap_or(head);
    let found = values.get(name).or_else(|| {
        // a path into a value (`{{ team.name }}`, `{{ list.0 }}`)
        let mut it = name.split('.');
        let mut v = values.get(it.next()?)?;
        for part in it {
            v = match part.parse::<usize>() {
                Ok(i) if v.is_array() => v.get(i)?,
                _ => v.get(part)?,
            };
        }
        Some(v)
    });
    let mut known = found.is_some();
    let mut out = found.map(text_of).unwrap_or_default();
    for f in parts {
        let f = f.trim();
        let (fname, arg) = f.split_once(':').map_or((f, ""), |(n, a)| (n.trim(), a.trim()));
        out = match fname {
            "upper" => out.to_uppercase(),
            "lower" => out.to_lowercase(),
            "trim" => out.trim().to_string(),
            "strip_at" => out.trim_start_matches('@').to_string(),
            "default" => {
                known = true;
                if out.is_empty() { arg.to_string() } else { out }
            }
            _ => out,
        };
    }
    known.then_some(out)
}

/// `text` with every `{{ … }}` filled in from `values`. One that names nothing there (and has
/// no `default`) stays as written, so braces typed as words survive.
pub fn fill(text: &str, values: &Values) -> String {
    if !text.contains("{{") {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find("{{") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let Some(end) = after.find("}}") else {
            out.push_str(&rest[start..]);
            return out;
        };
        match expr(&after[..end], values) {
            Some(v) => out.push_str(&v),
            None => out.push_str(&rest[start..start + 2 + end + 2]),
        }
        rest = &after[end + 2..];
    }
    out.push_str(rest);
    out
}

/// A composition clip's values for its composition's variables: the composition's defaults,
/// then the project's values for the names it declares, then the clip's own (its bindings
/// already filled in, see [`resolve_clip`]).
pub fn composition_values(media: &Media, clip: &Clip, project: &Values) -> Values {
    let mut out = Values::new();
    if let Some(info) = &media.composition {
        for v in &info.variables {
            if let Some(p) = project.get(&v.name) {
                out.insert(v.name.clone(), p.clone());
            } else if !v.default.is_null() {
                out.insert(v.name.clone(), v.default.clone());
            }
        }
    }
    for (k, v) in &clip.values {
        out.insert(k.clone(), v.clone());
    }
    out
}

/// Whether anything in `seq` is filled by values: a binding, or `{{` in a text clip's words or
/// a clip's values.
pub fn uses_values(seq: &Sequence) -> bool {
    seq.tracks.iter().flat_map(|t| &t.clips).any(|c| {
        !c.bind.is_empty()
            || matches!(&c.content, Some(Content::Text(s)) if s.text.contains("{{"))
            || c.values.values().any(|v| matches!(v, Value::String(s) if s.contains("{{")))
    })
}

/// Media made from files bound to clips, by path: probed once, kept with one id, so the renderer's
/// readers (by medium) keep reading them across edits.
fn medium_for(path: &Path) -> Option<Media> {
    static MADE: Mutex<BTreeMap<PathBuf, Option<Media>>> = Mutex::new(BTreeMap::new());
    let mut made = MADE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(m) = made.get(path) {
        return m.clone();
    }
    let m = Media::from_file(path).ok();
    if made.len() > 256 {
        made.clear();
    }
    made.insert(path.to_path_buf(), m.clone());
    m
}

/// The medium a `media` binding's value names: a media id among `media`, or a file's path (one
/// of `media` already, or added to them). `None`: nothing it names can be read.
fn bound_medium(v: &Value, media: &mut Vec<Media>) -> Option<lightair_model::Id> {
    let s = text_of(v);
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    if let Some(m) = media.iter().find(|m| m.id.to_string() == s) {
        return Some(m.id);
    }
    let path = Path::new(s);
    if let Some(m) = media.iter().find(|m| m.path == path) {
        return Some(m.id);
    }
    let m = medium_for(path)?;
    let id = m.id;
    media.push(m);
    Some(id)
}

/// `clip` filled in from `values`: its words' `{{ }}` and its values' strings, then each binding
/// (a bound property's own keys give way to the value). `media` is the project's: a `media`
/// binding to a file not among them adds it. A binding to a variable with no value, or a value
/// that doesn't fit the property, leaves the property as it was.
pub fn resolve_clip(clip: &mut Clip, media: &mut Vec<Media>, values: &Values) {
    if let Some(Content::Text(s)) = &mut clip.content
        && s.text.contains("{{")
    {
        s.text = fill(&s.text, values);
    }
    for v in clip.values.values_mut() {
        if let Value::String(s) = v
            && s.contains("{{")
        {
            *s = fill(s, values);
        }
    }
    if clip.bind.is_empty() {
        return;
    }
    let bind = clip.bind.clone();
    for (path, name) in &bind {
        let Some(v) = values.get(name) else { continue };
        bind_one(clip, media, path, v);
    }
}

/// One binding: property `path` of `clip` set to `v`.
fn bind_one(clip: &mut Clip, media: &mut Vec<Media>, path: &str, v: &Value) {
    let unkey = |clip: &mut Clip, props: &[&str]| {
        for p in props {
            clip.anim.remove(*p);
        }
    };
    match path {
        "text" => {
            if let Some(Content::Text(s)) = &mut clip.content {
                s.text = text_of(v);
            }
        }
        "text.color" | "text.colour" => {
            if let (Some(Content::Text(s)), Some((c, _))) = (&mut clip.content, colour_of(v)) {
                s.color = c;
                unkey(clip, &["text.color.r", "text.color.g", "text.color.b"]);
            }
        }
        "text.size" => {
            if let (Some(Content::Text(s)), Some(n)) = (&mut clip.content, number_of(v)) {
                s.size = n.max(1.0);
                unkey(clip, &["text.size"]);
            }
        }
        "shape.fill" => {
            if let (Some(Content::Shape(s)), Some((c, a))) = (&mut clip.content, colour_of(v)) {
                let alpha = a.unwrap_or_else(|| s.fill.map_or(1.0, |(_, a)| a));
                s.fill = Some((c, alpha));
                unkey(clip, &["shape.fill", "shape.fill.r", "shape.fill.g", "shape.fill.b"]);
            }
        }
        "media" => {
            if clip.content.is_none()
                && clip.compound.is_none()
                && let Some(id) = bound_medium(v, media)
            {
                clip.media = id;
            }
        }
        "x" | "y" | "scale" | "rotation" | "opacity" => {
            let Some(n) = number_of(v) else { return };
            let i = crate::keys::TRANSFORM.iter().position(|p| *p == path).unwrap_or(0);
            crate::keys::set_transform_field(&mut clip.transform, i, n);
            for k in &mut clip.keyframes {
                crate::keys::set_transform_field(&mut k.transform, i, n);
            }
            clip.anim.remove(path);
        }
        _ => {
            if let Some(name) = path.strip_prefix("values.") {
                clip.values.insert(name.to_string(), v.clone());
            } else if let Some((effect, setting)) = path.strip_prefix("fx.").and_then(|p| p.rsplit_once('.')) {
                // by the effect's id, else the first of that kind
                let at = clip
                    .effects
                    .iter()
                    .position(|e| e.id.to_string() == effect)
                    .or_else(|| clip.effects.iter().position(|e| e.kind == effect));
                if let Some(i) = at {
                    let id = clip.effects[i].id;
                    clip.effects[i].settings.insert(setting.to_string(), v.clone());
                    clip.anim.remove(&format!("fx.{id}.{setting}"));
                }
            }
        }
    }
}

/// Every clip of `seq` filled in ([`resolve_clip`]).
pub fn resolve_sequence(seq: &mut Sequence, media: &mut Vec<Media>, values: &Values) {
    if !uses_values(seq) {
        return;
    }
    for t in &mut seq.tracks {
        for c in &mut t.clips {
            resolve_clip(c, media, values);
        }
    }
}

/// A canvas's sequence filled in from its project's variables, owned: what the renderer draws
/// and an export mixes. [`Resolved::view`] reads it as a [`SeqRef`].
#[derive(Debug, Clone, PartialEq)]
pub struct Resolved {
    pub media: Vec<Media>,
    pub seq: Sequence,
    pub compounds: Vec<Canvas>,
    pub multicams: Vec<crate::multicam::Multicam>,
    pub variables: Vec<Variable>,
    /// Every variable's value ([`values_of`]).
    pub values: Values,
}

impl Resolved {
    /// `seq` with its variables' values filled into it and its compounds.
    pub fn of(seq: SeqRef<'_>) -> Resolved {
        let mut r = Resolved {
            media: seq.media.to_vec(),
            seq: seq.seq.clone(),
            compounds: seq.compounds.to_vec(),
            multicams: seq.multicams.to_vec(),
            variables: seq.variables.to_vec(),
            values: values_of(seq.variables, seq.values),
        };
        r.fill();
        r
    }

    /// Fills its sequence and compounds from its values.
    fn fill(&mut self) {
        resolve_sequence(&mut self.seq, &mut self.media, &self.values);
        for c in &mut self.compounds {
            resolve_sequence(&mut c.sequence, &mut self.media, &self.values);
        }
    }

    pub fn view(&self) -> SeqRef<'_> {
        SeqRef::new(&self.media, &self.seq)
            .with_compounds(&self.compounds)
            .with_multicams(&self.multicams)
            .with_values(&self.variables, &self.values)
    }
}
