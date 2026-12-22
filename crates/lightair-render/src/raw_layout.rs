//! A raw recording with its timeline (`lightair_store::raw_timeline`) in the Editor: every object
//! of what was on air, each on a track of its own, a clip for each stretch it showed, at its
//! place, moving where it moved and fading with the scene switches' transitions.
//!
//! - A recorded object plays its own picture-only file (`take.json`'s `video`, from when that
//!   file started). A screen is in its place like any other, with its look and what its zooms and
//!   pointer did ([`crate::take_screen`]): its zooms are on its clips, as they were live. A take from
//!   before those were kept has them made again from its clicks.
//! - A widget kept as data is a web composition ([`Media::recorded_widget`]): its page run again
//!   with what it was handed on air. One whose data stopped being kept during the take is that,
//!   then its recorded picture.
//! - An overlay recorded in a video shared with others is its own `.slot` file
//!   ([`crate::slots`]): a video like any other here. One that lost its place in it and came back
//!   has a file for each time.
//! - Pictures, colours and text are made again from their definitions: text with Live's look
//!   (font, size, colour, alignment, outline, box), so it stays editable.
//! - An object that never showed is kept, all along, on a hidden track.
//! - A remote guest's picture as it was on air is set aside (kept in the project, not placed)
//!   when their own recording is in the take; their own recording takes their object's place.
//! - Every part knows its take (`Media::raw_take`), so a take with no screen or camera still
//!   brings its sound, its guests and its unplaced files; and its clips the object they were
//!   (`Clip::object`), so the cameras a zoomed screen shrinks are found.

use std::path::{Path, PathBuf};

use lightair_model::{Id, ScreenZoomPointer};
use lightair_store::raw_timeline::{Look, Place, Stretch, TimedObject, Timeline};
use lightair_store::studio_take_scene::What;

use crate::edit::{Edit, Focus, Zoom};
use crate::sequence::{
    Clip, ClipEffect, CompositionInfo, Content, Keyframe, Media, MediaKind, Part, PartLook, Placement, SeqMut,
    ShapeKind, ShapeStyle, Span, TextStyle, Track, TrackKind, Transform,
};
use crate::take_screen::TakeScreen;

impl Media {
    /// The raw recording it's part of (kept in its extra fields as `"raw_take"`), when it isn't
    /// the take's main picture (which says so in `studio_take`).
    pub fn raw_take(&self) -> Option<PathBuf> {
        self.extra.get("raw_take").and_then(|v| v.as_str()).map(PathBuf::from)
    }

    pub fn set_raw_take(&mut self, folder: &Path) {
        if self.studio_take.is_none() && self.guest().is_none() {
            self.extra.insert("raw_take".into(), serde_json::Value::String(folder.to_string_lossy().into_owned()));
        }
    }

    /// Its see-through picture is kept as Live's compositor drew it, its colours times their
    /// opacity as light (a raw take's recordings with transparency), and drawn as such.
    pub fn premultiplied(&self) -> bool {
        self.extra.get("premultiplied").is_some_and(|v| *v == true)
    }

    /// It's see-through, from a raw take: laid over what's under it as light, as Live's
    /// compositor does, so its soft edges and panels look as they did on air.
    pub fn laid_as_light(&self) -> bool {
        self.raw_take().is_some() && (self.kind == MediaKind::Composition || self.premultiplied())
    }

    fn set_premultiplied(&mut self) {
        self.extra.insert("premultiplied".into(), true.into());
    }

    /// The raw recording it's from: its main picture's, or a part's.
    pub fn take_folder(&self) -> Option<PathBuf> {
        self.studio_take.clone().or_else(|| self.raw_take())
    }
}

impl Media {
    /// A widget a raw take kept as data (its folder, `widget.json` in it), as a composition: its
    /// settings the variables, the take's length. `None`: not one, or not readable.
    pub fn recorded_widget(folder: &Path) -> Option<Media> {
        let doc: serde_json::Value = serde_json::from_slice(&std::fs::read(folder.join("widget.json")).ok()?).ok()?;
        if !doc["format"].as_str()?.starts_with("lightair-recorded-widget/") {
            return None;
        }
        let pair = |v: &serde_json::Value| Some((v[0].as_u64()? as u32, v[1].as_u64()? as u32));
        let size = pair(&doc["size"])?;
        let info = CompositionInfo {
            index: "index.html".into(),
            fps: pair(&doc["fps"]).unwrap_or((60, 1)),
            variables: serde_json::from_value(doc["variables"].clone()).unwrap_or_default(),
            hash: doc["hash"].as_str().unwrap_or("").to_string(),
            ..Default::default()
        };
        // (built through its JSON form: the rest are its defaults)
        let mut m: Media = serde_json::from_value(serde_json::json!({
            "id": Id::new(),
            "name": doc["name"].as_str().unwrap_or("Widget"),
            "kind": "composition",
            "path": folder,
            "duration_ms": doc["duration_ms"].as_u64().unwrap_or(0).max(1),
            "width": size.0,
            "height": size.1,
        }))
        .ok()?;
        m.composition = Some(info);
        Some(m)
    }

    /// Whether it's a widget a raw take kept as data.
    pub fn is_recorded_widget(&self) -> bool {
        self.kind == MediaKind::Composition && self.path.join("widget.json").is_file()
    }
}

/// Why the widgets a raw recording has as pictures aren't kept as data, a line for each widget
/// (and each kept as data that can't be read), in plain words.
pub fn widget_notes(folder: &Path) -> Vec<String> {
    let Some(t) = Timeline::read(folder) else { return Vec::new() };
    let mut out: Vec<String> = t.pictures.iter().map(|(_, name, why)| format!("“{name}” is a video: {why}.")).collect();
    let take = read_take(folder);
    let blank = take["video"].as_array().into_iter().flatten().filter(|v| v["blank"] == true);
    out.extend(
        blank.filter_map(|v| {
            Some(format!("“{}” is blank: its page drew nothing while it recorded.", v["name"].as_str()?))
        }),
    );
    for o in &t.objects {
        let whats = std::iter::once(&o.what).chain(o.shown.iter().filter_map(|s| s.what.as_ref()));
        for w in whats {
            if let What::Widget { folder: f, .. } = w
                && Media::recorded_widget(&folder.join(f)).is_none()
            {
                out.push(format!("“{}” is missing: its recorded data can't be read.", o.name));
            }
        }
    }
    out
}

impl TextStyle {
    /// A Live text source's settings (`text_ft2` as the desktop writes them) as Live draws them:
    /// its words, font (face, weight, italic), size, colour, alignment (left unless set), a black
    /// outline, its box, and its width (a custom width with word wrap, else one line per line).
    pub fn of_live_text(s: &serde_json::Value) -> TextStyle {
        use lightair_model::Colour;
        let font = &s["font"];
        let flags = font["flags"].as_i64().unwrap_or(0);
        let bold = flags & 1 == 1;
        let family = font["face"].as_str().filter(|f| !f.is_empty()).map(str::to_string);
        let wrap = s["word_wrap"].as_bool().unwrap_or(false);
        let custom = s["custom_width"].as_u64().filter(|w| *w >= 100).map(|w| w as f32);
        TextStyle {
            text: s["text"].as_str().unwrap_or("").to_string(),
            size: font["size"].as_f64().unwrap_or(72.0) as f32,
            color: Colour::get(s, "color1", Colour::WHITE).rgb_u32(),
            bold,
            align: match s["align"].as_str() {
                Some("right") => 2,
                Some("center") | Some("centre") => 1,
                _ => 0,
            },
            background: s.get("background").and_then(Colour::of).map(|c| (c.rgb_u32(), c.a as f32 / 255.0)),
            outline: s["outline"].as_bool().unwrap_or(false).then_some(0x000000),
            width: match custom {
                Some(w) if wrap => w,
                _ => 65_536.0,
            },
            font: family.map(|f| {
                let r = lightair_fonts::FontRef::new(f, if bold { 700 } else { 400 });
                if flags & 2 != 0 { r.italic() } else { r }
            }),
        }
    }
}

fn read_take(folder: &Path) -> serde_json::Value {
    std::fs::read(folder.join("take.json")).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

/// Whether the guest with `key` has a picture of their own (here or coming) in the take.
fn has_own_picture(folder: &Path, key: &str) -> bool {
    lightair_store::raw_guests::read(folder).iter().any(|g| g.key == key && g.pictures().next().is_some())
}

/// A take's guests' pictures as they were on air (`take.json`'s video entries of kind "guest"),
/// those whose own recording is in the take: kept in the project, not placed.
pub fn guest_pictures_aside(folder: &Path, take: &serde_json::Value) -> Vec<(PathBuf, String)> {
    take["video"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|v| v["kind"] == "guest")
        .filter(|v| v["guest"].as_str().is_some_and(|k| has_own_picture(folder, k)))
        .filter_map(|v| {
            let name = v["name"].as_str().unwrap_or("Guest");
            Some((folder.join(v["file"].as_str()?), format!("{name} (on air)")))
        })
        .collect()
}

fn placement(p: &Place, canvas: (u32, u32)) -> Placement {
    Placement { x: p.x, y: p.y, w: p.w, h: p.h, rotation: p.rotation, opacity: p.opacity, canvas }
}

/// The spans of an object's stretches; a file that started at `file_start` plays from there.
fn spans(
    shown: &[Stretch],
    file_start: u64,
    canvas: (u32, u32),
    content: impl Fn(&What) -> Option<Content>,
) -> Vec<Span> {
    shown
        .iter()
        // (a file whose encoder came up a moment later begins then, in step with the rest)
        .filter(|s| s.to_ms > file_start)
        .map(|s| {
            let from = s.from_ms.max(file_start);
            Span {
                at_ms: from,
                len_ms: s.to_ms - from,
                from_ms: from - file_start,
                places: s.places.iter().map(|(t, p)| (t.saturating_sub(from), Some(placement(p, canvas)))).collect(),
                fade_in_ms: s.fade_in_ms,
                fade_out_ms: s.fade_out_ms,
                content: s.what.as_ref().and_then(&content),
                face_blur: None,
            }
        })
        .collect()
}

fn look_of(look: &Look, size: (u32, u32)) -> PartLook {
    let (w, h) = (size.0.max(1) as f32, size.1.max(1) as f32);
    PartLook {
        crop: (look.crop.0 as f32 / w, look.crop.1 as f32 / h, look.crop.2 as f32 / w, look.crop.3 as f32 / h),
        fill: look.fill,
        flip_h: look.flip_h,
        flip_v: look.flip_v,
        radius: look.radius,
    }
}

/// A raw recording's parts from its timeline: each object (bottom first) with its spans, then
/// each recorded mixer track's sound.
pub fn layout(folder: &Path, timeline: &Timeline) -> Vec<Part> {
    let mut out = objects(folder, timeline, false);
    out.extend(Media::studio_take_parts(folder).into_iter().filter(|m| m.kind == MediaKind::Audio).map(Part::of));
    out
}

/// A slate's objects (bottom first) with their spans, from the timeline kept of the slates sent
/// during a take's privacy cuts: each in its place as it was sent (a guest is as on air).
pub(crate) fn slate_layout(folder: &Path, timeline: &Timeline) -> Vec<Part> {
    objects(folder, timeline, true).into_iter().filter(|p| !p.hidden).collect()
}

fn objects(folder: &Path, timeline: &Timeline, slate: bool) -> Vec<Part> {
    let take = read_take(folder);
    let videos: Vec<&serde_json::Value> = take["video"].as_array().map(|a| a.iter().collect()).unwrap_or_default();
    let canvas = timeline.canvas;
    let (cw, ch) = (canvas.0.max(1) as f32, canvas.1.max(1) as f32);
    let content_of = |what: &What, place: &Place, own: Option<(f32, f32)>, fill: bool| -> Option<Content> {
        Some(match what {
            What::StyledText { settings } => Content::Text(TextStyle::of_live_text(settings)),
            What::Text { text, size, color, bold } => Content::Text(TextStyle {
                text: text.clone(),
                size: *size,
                color: *color,
                bold: *bold,
                align: 0,
                background: None,
                outline: None,
                width: (place.w * cw).max(*size),
                font: None,
            }),
            What::Colour { color, alpha } => Content::Shape(ShapeStyle {
                shape: ShapeKind::Rectangle,
                // (fitted in its box, it keeps its own shape)
                width: own.filter(|_| !fill).map_or(place.w * cw, |o| (place.w * cw).min(place.h * ch * o.0 / o.1)),
                height: own.filter(|_| !fill).map_or(place.h * ch, |o| (place.h * ch).min(place.w * cw * o.1 / o.0)),
                fill: Some((*color, *alpha)),
                stroke: None,
                radius: 0.0,
            }),
            _ => return None,
        })
    };
    let mut out = Vec::new();
    let by_file = |o: TimedObject| by_file(&o, &videos);
    for (o, videos) in timeline.objects.iter().flat_map(by_kept).flat_map(by_file) {
        let Some(mut part) = object_part(folder, timeline, &o, &videos, slate, &content_of) else { continue };
        part.object = Some(o.id);
        part.known_by = Some((o.source, o.name.clone(), o.link));
        part.shrinks = o.shrinks.clone().map(Box::new);
        out.push(part);
    }
    out
}

/// An object as the parts it's kept as: a widget's data, and its picture where that was recorded
/// instead, each with its own stretches; any other as it is.
fn by_kept(o: &TimedObject) -> Vec<TimedObject> {
    let kept = |w: &What| matches!(w, What::Widget { .. } | What::Recorded { .. });
    if !kept(&o.what) || o.shown.iter().all(|s| s.what.is_none()) {
        return vec![o.clone()];
    }
    let mut out: Vec<TimedObject> = Vec::new();
    for s in &o.shown {
        let what = s.what.as_ref().filter(|w| kept(w)).unwrap_or(&o.what);
        let at = match out.iter().position(|p| p.what == *what) {
            Some(i) => i,
            None => {
                out.push(TimedObject { what: what.clone(), shown: Vec::new(), ..o.clone() });
                out.len() - 1
            }
        };
        out[at].shown.push(Stretch { what: None, ..s.clone() });
    }
    out
}

/// A recorded object with each of its files and the stretches it was in it (most have one file).
fn by_file<'a>(o: &TimedObject, videos: &[&'a serde_json::Value]) -> Vec<(TimedObject, Vec<&'a serde_json::Value>)> {
    let What::Recorded { source } = &o.what else { return vec![(o.clone(), videos.to_vec())] };
    let id = source.to_string();
    let mine: Vec<&serde_json::Value> = videos.iter().filter(|v| v["input"].as_str() == Some(&id)).copied().collect();
    if mine.len() < 2 {
        return vec![(o.clone(), videos.to_vec())];
    }
    let mut out = Vec::new();
    for v in mine {
        let (from, to) = (v["start_ms"].as_u64().unwrap_or(0), v["until_ms"].as_u64().unwrap_or(u64::MAX));
        let shown = o.shown.iter().filter(|s| s.to_ms > from && s.from_ms < to);
        let shown: Vec<Stretch> = shown.map(|s| Stretch { to_ms: s.to_ms.min(to), ..s.clone() }).collect();
        if !shown.is_empty() {
            out.push((TimedObject { shown, ..o.clone() }, vec![v]));
        }
    }
    out
}

/// A widget's effects as they were live, as the clip's own: the catalog's shaders, drawn alike.
fn effects_of(o: &TimedObject) -> Vec<ClipEffect> {
    let list = o.effects.as_array().into_iter().flatten();
    list.filter_map(|e| {
        let kind = e["kind"].as_str().filter(|k| k.starts_with("fx."))?;
        let mut fx = ClipEffect::new(kind, e["settings"].as_object().cloned().unwrap_or_default());
        fx.on = e["on"].as_bool().unwrap_or(true);
        Some(fx)
    })
    .collect()
}

/// How a screen looked live for most of the time it showed.
fn live_look(o: &TimedObject) -> Option<ScreenZoomPointer> {
    let shown =
        |a: u64, b: u64| -> u64 { o.shown.iter().map(|s| s.to_ms.min(b).saturating_sub(s.from_ms.max(a))).sum() };
    let until = |i: usize| o.looks.get(i + 1).map_or(u64::MAX, |n| n.0);
    let most = o.looks.iter().enumerate().max_by_key(|(i, (from, _))| shown(*from, until(*i)));
    most.map_or_else(|| o.screen.as_deref().cloned(), |(_, (_, look))| look.clone())
}

/// `m`, the file of screen object `o`, as that screen: how it looked, and what the take kept of it.
/// Its zooms when those aren't the recorded ones.
fn screen_medium(
    folder: &Path,
    timeline: &Timeline,
    o: &TimedObject,
    entry: &serde_json::Value,
    m: &mut Media,
) -> Option<Vec<Zoom>> {
    let start = entry["start_ms"].as_u64().unwrap_or(0);
    let recorded = timeline.version > 0;
    let mut s = TakeScreen::new(o.id, o.source, start, live_look(o).filter(|_| recorded));
    s.recorded = recorded;
    s.pointer_in_file = entry["pointer"] == true;
    s.cameras = timeline
        .objects
        .iter()
        .filter(|c| c.scene == o.scene && lightair_model::kinds::is_camera(&c.kind))
        .map(|c| (c.id, c.name.clone()))
        .collect();
    m.studio_take = Some(folder.to_path_buf());
    // (its zooms are its clips': a reader from before that draws none of its own)
    m.zooms = Some(Vec::new());
    m.screen = Some(Box::new(s));
    if recorded {
        return None;
    }
    let edit = Edit::load(&folder.join("edit.json")).ok()?;
    Some(as_edited(m, &edit))
}

/// The main picture of a take from before there were timelines, as a screen when it's one.
pub(crate) fn old_screen(folder: &Path, mut m: Media) -> Part {
    let take = read_take(folder);
    let videos: Vec<&serde_json::Value> = take["video"].as_array().map(|a| a.iter().collect()).unwrap_or_default();
    let entry = crate::export::studio_take_screen(&videos)
        .filter(|v| v["file"].as_str().is_some_and(|f| folder.join(f) == m.path) && m.studio_take.is_some());
    let Some(entry) = entry else { return Part::of(m) };
    let source: Id = serde_json::from_value(entry["input"].clone()).unwrap_or_else(|_| Id::nil());
    m.screen = Some(Box::new(TakeScreen::new(source, source, entry["start_ms"].as_u64().unwrap_or(0), None)));
    m.zooms = Some(Vec::new());
    // (one never looked at yet: with its clicks' zooms, as it was to open)
    let edit = Edit::load(&folder.join("edit.json")).unwrap_or_else(|_| {
        let mut e = Edit::new(m.duration_ms.max(1));
        if let Some(log) = m.take_log() {
            e.zooms = crate::zoom::auto(&log, m.duration_ms);
        }
        e
    });
    let zooms = as_edited(&mut m, &edit);
    Part { zooms: Some(zooms), ..Part::of(m) }
}

/// The screen of `part`, from a take that didn't keep how it looked, as `edit` (its look in the
/// workspace) has it.
pub(crate) fn looks_as(part: &mut Part, edit: &Edit) {
    if let Some(m) = &mut part.media {
        part.zooms = Some(as_edited(m, edit));
    }
}

/// `m`, a screen whose live look isn't known, looking as `edit` says: its zooms, on it.
fn as_edited(m: &mut Media, edit: &Edit) -> Vec<Zoom> {
    let duration = m.duration_ms;
    let log = m.take_log();
    let zooms: Vec<Zoom> = edit.zooms.iter().filter(|z| z.loupe.is_none()).cloned().collect();
    // made from its clicks: made again as they're made live, in on the click; else as they are
    let clicks = log.as_ref().map(|l| crate::zoom::auto(l, duration)).unwrap_or_default();
    let theirs = |z: &Zoom| clicks.iter().any(|c| c.start_ms == z.start_ms && c.end_ms == z.end_ms);
    let from_clicks = !zooms.is_empty() && zooms.iter().all(theirs);
    let always = matches!(&zooms[..], [z] if z.start_ms == 0 && z.end_ms >= duration && z.focus == Focus::Pointer);
    let p = edit.pointer;
    let look = ScreenZoomPointer {
        zoom: match (always, zooms.is_empty()) {
            (true, _) => ScreenZoomPointer::ZOOM_ALWAYS,
            (_, true) => ScreenZoomPointer::ZOOM_OFF,
            _ => ScreenZoomPointer::ZOOM_CLICKS,
        },
        zoom_scale: zooms.first().map_or(2.0, |z| z.scale),
        pointer_drawn: true,
        pointer_hidden: p.hidden,
        pointer_style: p.style,
        pointer_size: p.size,
        pointer_smoothing: p.smoothing,
        pointer_idle_s: match (p.idle_hide, p.idle_s > 0.0) {
            (true, true) => p.idle_s,
            (true, false) => 2.0,
            _ => 0.0,
        },
        clicks: p.clicks,
        keys: edit.keys,
        click_sound: edit.click_sound,
        ..ScreenZoomPointer::default()
    };
    let made = match from_clicks {
        true => crate::screen_zoom::made(&look, log.as_deref(), duration),
        false => zooms,
    };
    if let Some(s) = &mut m.screen {
        (s.live, s.look) = (Some(look.clone()), Some(look));
        s.frame = crate::edit::Look { backdrop: -1, ..edit.look };
        s.backdrop = edit.backdrop_now();
        s.masks = edit.masks.clone();
        s.hide_typing = p.hide_typing;
        s.keys_hidden = edit.keys_hidden.clone();
        s.pointer_hidden = edit.pointer_hidden.clone();
    }
    made
}

/// What a carried object is drawn from: what it is, its first place, its source's own size, filling its box.
type ContentOf<'a> = dyn Fn(&What, &Place, Option<(f32, f32)>, bool) -> Option<Content> + 'a;

fn object_part(
    folder: &Path,
    timeline: &Timeline,
    o: &TimedObject,
    videos: &[&serde_json::Value],
    slate: bool,
    content_of: &ContentOf,
) -> Option<Part> {
    let (canvas, duration_ms) = (timeline.canvas, timeline.duration_ms);
    let first = o.shown.first().and_then(|s| s.places.first()).map_or(o.place, |(_, p)| *p);
    let place = Some(placement(&first, canvas));
    let side = |k: &str| o.settings[k].as_f64().filter(|v| *v > 0.0).map(|v| v as f32);
    let own = side("width").zip(side("height"));
    let content = |w: &What| content_of(w, &first, own, o.look.fill);
    let mut part = match &o.what {
        What::Recorded { source } => {
            let id = source.to_string();
            let entry = videos.iter().find(|v| v["input"].as_str() == Some(id.as_str()))?;
            // a guest's own recording takes their place: what was on air is kept aside
            if !slate && entry["kind"] == "guest" && entry["guest"].as_str().is_some_and(|k| has_own_picture(folder, k))
            {
                return None;
            }
            let start = entry["start_ms"].as_u64().unwrap_or(0);
            let mut m = Media::from_file(&folder.join(entry["file"].as_str()?)).ok()?;
            m.name = o.name.clone();
            if entry["alpha"] == true {
                m.set_premultiplied();
            }
            let mut zooms = None;
            if entry["kind"] == "screen" && !slate {
                zooms = screen_medium(folder, timeline, o, entry, &mut m);
            }
            // (its crop counts in the pixels it was captured with, not its file's)
            let captured = |i: usize| entry["captured"][i].as_u64().map(|v| v as u32);
            let size = captured(0).zip(captured(1)).unwrap_or((m.width, m.height));
            Part {
                name: o.name.clone(),
                spans: crate::face_blur::over(spans(&o.shown, start, canvas, content), entry),
                look: Some(look_of(&o.look, size)),
                media: Some(m),
                place,
                zooms,
                zooms_on_canvas: timeline.zooms == Some(lightair_store::raw_timeline::Zooms::Canvas),
                ..Part::default()
            }
        }
        What::Widget { folder: kept, .. } => {
            let mut m = Media::recorded_widget(&folder.join(kept))?;
            m.name = o.name.clone();
            let size = (m.width, m.height);
            Part {
                name: o.name.clone(),
                // (its time is the take's)
                spans: spans(&o.shown, 0, canvas, content),
                look: Some(look_of(&o.look, size)),
                media: Some(m),
                place,
                effects: effects_of(o),
                ..Part::default()
            }
        }
        What::Image { file } => {
            let mut m = Media::from_file(&folder.join(file)).ok()?;
            m.name = o.name.clone();
            let size = (m.width, m.height);
            Part {
                name: o.name.clone(),
                spans: spans(&o.shown, 0, canvas, content),
                look: Some(look_of(&o.look, size)),
                media: Some(m),
                place,
                ..Part::default()
            }
        }
        What::Video { path } => {
            let mut m = Media::from_file(&folder.join(path)).ok()?;
            m.name = o.name.clone();
            Part {
                name: o.name.clone(),
                spans: spans(&o.shown, 0, canvas, content),
                media: Some(m),
                place,
                ..Part::default()
            }
        }
        what => Part {
            name: o.name.clone(),
            content: Some(content(what)?),
            spans: spans(&o.shown, 0, canvas, content),
            place,
            ..Part::default()
        },
    };
    if part.spans.is_empty() {
        // never shown: kept all along, hidden (a recorded one has no file to keep)
        if matches!(o.what, What::Recorded { .. }) {
            return None;
        }
        part.hidden = true;
        part.spans = vec![Span {
            at_ms: 0,
            len_ms: duration_ms.max(1),
            places: vec![(0, Some(placement(&o.place, canvas)))],
            ..Span::default()
        }];
    }
    Some(part)
}

impl SeqMut<'_> {
    /// Where a picture `base` big (a medium fitted to the frame, or made content) goes so that
    /// what its crop leaves is in the box `p`, fitted (or filling it, cut to it): its transform
    /// and its crop.
    fn timed_transform(&self, base: (f32, f32), p: &Placement, look: &PartLook) -> (Transform, (f32, f32, f32, f32)) {
        let (w, h) = (self.size.0 as f32, self.size.1 as f32);
        let (bx, by, bw, bh) = (p.x * w, p.y * h, p.w * w, p.h * h);
        let (mut l, mut t, mut r, mut b) = look.crop;
        let (cw, ch) = ((1.0 - l - r).max(0.01), (1.0 - t - b).max(0.01));
        let (fw, fh) = (base.0.max(1.0) * cw, base.1.max(1.0) * ch);
        let fit = (bw / fw).min(bh / fh);
        let scale = if look.fill {
            let s = (bw / fw).max(bh / fh);
            // the overflow cut away, evenly
            let over_x = ((fw * s - bw) / (base.0.max(1.0) * s)).max(0.0) / 2.0;
            let over_y = ((fh * s - bh) / (base.1.max(1.0) * s)).max(0.0) / 2.0;
            (l, r, t, b) = (l + over_x, r + over_x, t + over_y, b + over_y);
            s
        } else {
            fit
        };
        // what's left after the crop is centred in the box
        let shift = ((l - r) / 2.0 * base.0 * scale, (t - b) / 2.0 * base.1 * scale);
        let tr = Transform {
            x: bx + bw / 2.0 - w / 2.0 - shift.0,
            y: by + bh / 2.0 - h / 2.0 - shift.1,
            scale,
            rotation: p.rotation,
            opacity: p.opacity,
        };
        (tr, (l, t, r, b))
    }

    /// Places a raw recording's part that has spans from `start`: a clip for each span on a
    /// track of its own over the rest, named for it (hidden when it never showed). The clips.
    pub(crate) fn place_timed(&mut self, part: Part, start: u64) -> Vec<Id> {
        let (w, h) = (self.size.0 as f32, self.size.1 as f32);
        let k = part
            .place
            .or_else(|| part.spans.iter().flat_map(|s| s.places.iter()).find_map(|(_, p)| *p))
            .map_or(1.0, |p| h / p.canvas.1.max(1) as f32);
        let scaled = |c: &Content| {
            let mut c = c.clone();
            match &mut c {
                Content::Text(t) => {
                    t.size *= k;
                    t.width *= k;
                    t.background = t.background.filter(|b| b.1 > 0.0);
                }
                Content::Shape(sh) => {
                    sh.width *= k;
                    sh.height *= k;
                    sh.radius *= k;
                }
            }
            c
        };
        let media = part.media.map(|m| self.add_media(m));
        let kind = match media.and_then(|m| self.media(m)) {
            Some(m) if m.kind == MediaKind::Audio => TrackKind::Audio,
            _ => TrackKind::Video,
        };
        let look = part.look.unwrap_or_default();
        let mut track = Track::empty(kind);
        track.name = Some(part.name.clone());
        track.hidden = part.hidden;
        let mut ids = Vec::new();
        for span in &part.spans {
            let len = span.len_ms.max(1);
            let mut clip = Clip::new(media.unwrap_or_else(Id::nil), start + span.at_ms, len);
            // the size its picture is drawn at before it's placed
            let base = match media.and_then(|m| self.media(m)) {
                Some(m) => {
                    clip.in_ms = span.from_ms;
                    clip.out_ms = span.from_ms + len;
                    let (_, _, fw, fh) = if m.width > 0 && m.height > 0 {
                        crate::compose::fit(m.width as f32 / m.height as f32, 0.0, 0.0, w, h)
                    } else {
                        (0.0, 0.0, w, h)
                    };
                    (fw, fh)
                }
                None => {
                    let Some(c) = span.content.as_ref().or(part.content.as_ref()).map(scaled) else { continue };
                    let size = match &c {
                        Content::Text(t) => {
                            let s = crate::generate::text(t).size;
                            (s.0 as f32, s.1 as f32)
                        }
                        Content::Shape(sh) => (sh.width, sh.height),
                    };
                    clip.content = Some(c);
                    // (on the take's clock, as its files are: linked clips stay in step)
                    clip.in_ms = span.at_ms;
                    clip.out_ms = span.at_ms + len;
                    size
                }
            };
            let at = |p: &Option<Placement>| match p {
                Some(p) => self.timed_transform(base, p, &look),
                None => (Transform::default(), look.crop),
            };
            let places: Vec<(u64, Transform)> = span.places.iter().map(|(t, p)| (*t, at(p).0)).collect();
            let first = span.places.first().map(|(_, p)| at(p));
            if let Some((tr, crop)) = first {
                clip.transform = tr;
                clip.crop = crop;
            }
            clip.flip_h = look.flip_h;
            clip.flip_v = look.flip_v;
            clip.radius = look.radius;
            // (what has no time of its own is on the take's clock)
            let still = media.and_then(|m| self.media(m)).is_none_or(|m| m.kind == MediaKind::Image);
            if let Some(folder) = part.take.as_ref().filter(|_| still) {
                crate::covers::placed_by(&mut clip, folder);
            }
            clip.effects = part.effects.clone();
            clip.effects.extend(span.face_blur.clone());
            clip.keyframes = keyframes(&places, len, span.fade_in_ms, span.fade_out_ms);
            clip.object = part.object;
            clip.was =
                part.known_by.clone().zip(span.places.first().and_then(|p| p.1)).map(|((source, name, link), p)| {
                    let scale = clip.transform.scale;
                    Box::new(crate::scene_clips::WasObject { source, name, link, size: (p.w, p.h), scale })
                });
            clip.shrinks = part.shrinks.clone();
            ids.push(clip.id);
            track.clips.push(clip);
        }
        if track.clips.is_empty() {
            return ids;
        }
        track.sort();
        match kind {
            // over what's there: later objects were drawn over earlier ones
            TrackKind::Video => self.tracks.insert(0, track),
            TrackKind::Audio => self.tracks.push(track),
        }
        self.place_screen(&ids, part.zooms);
        ids
    }

    /// The zooms of a take's screen just placed as `clips`: on them (`zooms`, else those it did
    /// live).
    pub(crate) fn place_screen(&mut self, clips: &[Id], zooms: Option<Vec<Zoom>>) {
        let Some(m) = clips.first().and_then(|c| self.clip(*c)).and_then(|c| self.media(c.media)) else { return };
        if m.screen.is_none() {
            return;
        }
        let zooms = zooms.unwrap_or_else(|| m.live_zooms());
        for c in clips {
            if let Some(c) = self.clip_mut(*c) {
                c.zooms = zooms.clone();
            }
        }
    }

    /// Moves a screen clip's zooms (`only`: that one, by its place in the clip's) onto the canvas's
    /// zoom track: when they were, as far in, looking at the same place on the canvas (or at the
    /// pointer still), the cameras its look shrinks staying put and getting as small. One is left
    /// where it is when another zoom of the canvas is there. How many moved.
    pub fn zooms_to_canvas(&mut self, clip: Id, only: Option<usize>) -> usize {
        let Some(c) = self.clip(clip).cloned() else { return 0 };
        let Some(m) = self.media(c.media).cloned() else { return 0 };
        let look = m.screen.as_ref().and_then(|s| s.look.clone());
        // the cameras it shrinks, by their media here, whichever tracks they're on
        let mut stay: Vec<Id> = Vec::new();
        for camera in look.iter().flat_map(|l| &l.shrink) {
            for c in self.tracks.iter().flat_map(|t| &t.clips).filter(|c| c.object == Some(*camera)) {
                if !stay.contains(&c.media) {
                    stay.push(c.media);
                }
            }
        }
        let mut moved = Vec::new();
        for (i, z) in c.zooms.iter().enumerate().filter(|(i, _)| only.is_none_or(|o| o == *i)) {
            let (s0, s1) = (z.start_ms.max(c.in_ms), z.end_ms.min(c.out_ms));
            if s1 <= s0 {
                continue;
            }
            let at = |s: u64| c.start_ms + c.rel_of((s - c.in_ms) as f64).round() as u64;
            let (a, b) = (at(s0), at(s1));
            if self.zooms.iter().any(|o| a < o.end_ms && o.start_ms < b) {
                continue;
            }
            let focus = match z.focus {
                Focus::Pointer => Focus::Pointer,
                Focus::Point { x, y } => {
                    let half = 0.5 / z.scale.max(1.0);
                    // (what it showed the middle of: its view stays on the screen)
                    let p = (x.clamp(half, 1.0 - half), y.clamp(half, 1.0 - half));
                    let (x, y) = self.view().point_of(&c, &m, p, a);
                    // and the canvas's on the canvas
                    Focus::Point { x: x.clamp(half, 1.0 - half), y: y.clamp(half, 1.0 - half) }
                }
            };
            let to = look.as_ref().map_or(0.65, |l| l.shrink_to);
            self.zooms.push(Zoom { auto: z.auto, stay: stay.clone(), stay_to: to, ..Zoom::new(a, b, z.scale, focus) });
            moved.push((i, (z.start_ms, z.end_ms)));
        }
        self.zooms.sort_by_key(|z| z.start_ms);
        if let Some(c) = self.clip_mut(clip) {
            let mut i = 0;
            c.zooms.retain(|_| {
                i += 1;
                !moved.iter().any(|(m, _)| *m == i - 1)
            });
            c.zooms_gone.extend(moved.iter().map(|m| m.1));
        }
        moved.len()
    }

    /// A raw recording's guests' own pictures among `clips` (their files, placed by
    /// [`crate::guests`]) put where their object was on air, when the take's timeline has it.
    /// Their Face blur is on them as it was live. The clips that made.
    pub(crate) fn place_guest_pictures(&mut self, folder: &Path, clips: &[Id]) -> Vec<Id> {
        let timeline = Timeline::read(folder);
        let mut made = Vec::new();
        for c in clips {
            let Some(key) = self
                .clip(*c)
                .and_then(|cl| self.media(cl.media))
                .and_then(|m| m.guest())
                .filter(|g| g.kind.picture())
                .map(|g| g.key)
            else {
                continue;
            };
            let cut = self.blur_guest(*c, folder, &key);
            made.extend(cut.iter().copied());
            let Some(timeline) = &timeline else { continue };
            let Some(o) = timeline.objects.iter().find(|o| o.source.to_string() == key) else { continue };
            let first = o.shown.first().and_then(|s| s.places.first()).map_or(o.place, |(_, p)| *p);
            let p = placement(&first, timeline.canvas);
            let size = self.clip(*c).and_then(|cl| self.media(cl.media)).map(|m| (m.width, m.height)).unwrap_or((0, 0));
            let (w, h) = (self.size.0 as f32, self.size.1 as f32);
            let (_, _, fw, fh) = if size.0 > 0 && size.1 > 0 {
                crate::compose::fit(size.0 as f32 / size.1 as f32, 0.0, 0.0, w, h)
            } else {
                (0.0, 0.0, w, h)
            };
            let look = look_of(&o.look, size);
            let (tr, crop) = self.timed_transform((fw, fh), &p, &look);
            for id in std::iter::once(*c).chain(cut) {
                let Some(cl) = self.clip_mut(id) else { continue };
                cl.transform = tr;
                cl.crop = crop;
                cl.radius = look.radius;
                cl.flip_h = look.flip_h;
                cl.flip_v = look.flip_v;
                cl.object = Some(o.id);
                cl.shrinks = o.shrinks.clone().map(Box::new);
            }
        }
        made
    }
}

/// A clip's keyframes for its places (ms from its start: each move a jump) and its fades in and
/// out (its opacity from and to nothing); none when it neither moves nor fades.
fn keyframes(places: &[(u64, Transform)], len: u64, fade_in: u64, fade_out: u64) -> Vec<Keyframe> {
    if places.len() < 2 && fade_in == 0 && fade_out == 0 {
        return Vec::new();
    }
    let place_at = |t: u64| {
        places.iter().rev().find(|(at, _)| *at <= t).or(places.first()).map_or_else(Transform::default, |p| p.1)
    };
    let fade_at = |t: u64| {
        let mut k = 1.0f32;
        if fade_in > 0 && t < fade_in {
            k = k.min(t as f32 / fade_in as f32);
        }
        if fade_out > 0 && t + fade_out > len {
            k = k.min(len.saturating_sub(t) as f32 / fade_out as f32);
        }
        k
    };
    let mut times: Vec<u64> = vec![0, len];
    for (at, _) in places.iter().skip(1) {
        times.push(at.saturating_sub(1));
        times.push(*at);
    }
    if fade_in > 0 {
        times.push(fade_in.min(len));
    }
    if fade_out > 0 {
        times.push(len.saturating_sub(fade_out));
    }
    times.sort_unstable();
    times.dedup();
    times
        .into_iter()
        .map(|t| {
            // (just before a move: where it was)
            let mut tr = place_at(t);
            tr.opacity *= fade_at(t);
            Keyframe { at_ms: t, transform: tr }
        })
        .collect()
}
