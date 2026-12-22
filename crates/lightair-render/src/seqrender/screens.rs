//! Raw takes' screens in a sequence (docs/plans/raw-takes-as-live.md, 1d): each drawn as the show
//! drew it ([`crate::screen_draw`]), its zooms moving only the picture inside its box, its pointer,
//! clicks and keys over it; the cameras its look names shrinking with its zoom; and the canvas's own
//! zooms, which move everything but the cameras ticked to stay put.

use std::collections::HashMap;
use std::ops::Range;
use std::sync::Arc;

use lightair_model::Id;

use super::{Pic, SequenceRenderer, even};
use crate::compose::{Compositor, Frame, Place, fit};
use crate::edit::{Look, Zoom};
use crate::media::Picture;
use crate::pointer::Track;
use crate::screen_draw::{Marks, Painter, Pose, Rect, SystemPicture, WHOLE};
use crate::screen_zoom::{Path, is_recorded, scale_of, under_way};
use crate::sequence::{Clip, Media, SEQUENCE_VERSION, media_of};
use crate::shrink::{self, Shrunk};
use crate::take_screen::{Inputs, TakeScreen};
use lightair_store::views::PointerPicture;

/// What's kept of the takes' screens from one frame to the next.
#[derive(Default)]
pub(super) struct Screens {
    painter: Painter,
    /// By medium: its screen's look and files, read once.
    of: HashMap<Id, Arc<State>>,
    /// By clip: the way of its edited zooms, and what it was worked out from.
    paths: HashMap<Id, (PathKey, Option<Arc<Path>>)>,
    /// By clip: the texture its picture is drawn into.
    targets: HashMap<Id, Option<wgpu::Texture>>,
    /// By medium: the card around it.
    cards: HashMap<Id, Card>,
    /// By clip: what it showed of its screen in the frame being drawn.
    views: HashMap<Id, Rect>,
}

/// The zooms, the stretch and the motion a path is for.
type PathKey = (Vec<Zoom>, (u64, u64), f32);

struct Card {
    of: (Look, Option<crate::sequence::Background>, (u32, u32)),
    compositor: Compositor,
}

/// A take's screen, read.
struct State {
    screen: TakeScreen,
    inputs: Arc<Inputs>,
    /// The pointer as its settings have it, worked out from the log (made when it isn't as it was
    /// recorded).
    track: std::sync::OnceLock<Option<Track>>,
    keys: Option<crate::keycaps::Track>,
    /// The system pointer's pictures the take kept, by their number.
    pictures: std::sync::Mutex<HashMap<u16, Option<Arc<PointerPicture>>>>,
    duration_ms: u64,
    pointer: crate::edit::Pointer,
}

impl State {
    fn new(m: &Media, screen: &TakeScreen) -> Option<State> {
        let inputs = m.take_inputs()?;
        let edit = m.take_edit();
        let keys = edit.keys.on.then(|| {
            crate::keycaps::Track::build(&crate::keycaps::events_of(&inputs.log), &edit.keys, &edit.keys_hidden)
        });
        Some(State {
            screen: screen.clone(),
            inputs,
            track: Default::default(),
            keys,
            pictures: Default::default(),
            duration_ms: m.duration_ms,
            pointer: edit.pointer,
        })
    }

    /// `ms` of its medium on the take's clock (µs).
    fn us(&self, ms: f64) -> u64 {
        (ms.max(0.0) as u64 + self.screen.start_ms) * 1000
    }

    fn track(&self) -> Option<&Track> {
        self.track
            .get_or_init(|| {
                (!self.inputs.log.records.is_empty()).then(|| {
                    Track::build_with(&self.inputs.log, self.duration_ms, &self.pointer)
                        .with_hidden(&self.screen.pointer_hidden)
                })
            })
            .as_ref()
    }

    /// The view it had live at `ms`.
    fn live_view(&self, ms: f64) -> Option<Rect> {
        self.inputs.kept.views.at(self.us(ms)).filter(|v| *v != WHOLE)
    }

    /// The pointer drawn live at `ms`: where on the screen (shares of it), and how.
    fn live_pointer(&self, ms: f64) -> Option<((f32, f32), lightair_store::views::Pointer)> {
        let us = self.us(ms);
        let p = self.inputs.kept.pointers.at(us).flatten()?;
        let v = self.inputs.kept.views.at(us).unwrap_or(WHOLE);
        Some(((v.0 + p.at.0 * v.2, v.1 + p.at.1 * v.3), p))
    }

    /// Where the pointer is at `ms` (shares of the screen), drawn or not: what a zoom follows.
    fn pointer_at(&self, ms: f64) -> Option<(f32, f32)> {
        if self.screen.pointer_as_live()
            && let Some((at, _)) = self.live_pointer(ms)
        {
            return Some(at);
        }
        self.track()?.at_f(ms, 1.0).map(|p| (p.x, p.y))
    }

    fn picture(&self, folder: &std::path::Path, n: u16) -> Option<Arc<PointerPicture>> {
        let mut all = self.pictures.lock().unwrap_or_else(|e| e.into_inner());
        all.entry(n).or_insert_with(|| PointerPicture::read(folder, n).map(Arc::new)).clone()
    }

    /// The pointer to draw at `ms` on a picture `size` pixels big: how it looks, where it is, and
    /// the system's own picture of it when the take has that.
    fn pose(&self, m: &Media, ms: u64, size: (f32, f32)) -> Option<(Marks, Pose, Option<Arc<PointerPicture>>)> {
        let look = self.screen.look.as_ref().filter(|l| !l.pointer_hidden);
        // (as captured: the file's own pointer, or, where the capture left it out, a plain one)
        let plain = !look.is_some_and(|l| l.pointer_drawn);
        if plain && self.screen.pointer_in_file || look.is_none() && self.screen.look.is_some() {
            return None;
        }
        let on = |(x, y): (f32, f32)| (x * size.0, y * size.1);
        let marks = match look.filter(|_| !plain) {
            Some(l) => Marks { style: l.pointer_style, size: l.pointer_size, clicks: l.clicks, plain: false },
            None => Marks { style: 0, size: 1.0, clicks: 0, plain: true },
        };
        // hidden by hand for a while
        let shown = self.track().map_or(1.0, |t| t.chosen_opacity(ms));
        if let Some((at, p)) = self.live_pointer(ms as f64).filter(|_| self.screen.pointer_as_live()) {
            let picture = p.picture.and_then(|n| self.picture(m.studio_take.as_ref()?, n));
            let system = picture.as_ref().map(|p| p.hot);
            let pose = Pose { at: on(at), tilt: p.tilt, opacity: p.opacity * shown, shape: p.shape, system };
            return Some((marks, pose, picture));
        }
        // (recorded, and none was drawn then: the pointer hadn't shown yet, or was off the screen)
        let p = self.track()?.at(ms, self.inputs.points.0)?;
        let at = match plain {
            true => self
                .inputs
                .log
                .pointer_at(std::time::Duration::from_millis(ms))
                .map(|(x, y)| (x / self.inputs.points.0.max(1.0), y / self.inputs.points.1.max(1.0)))?,
            false => (p.x, p.y),
        };
        // the picture of it the take has for then, when it's one Lightair has no shape for
        let kept = self.inputs.kept.pointers.at(self.us(ms as f64)).flatten().and_then(|p| p.picture);
        let picture = kept.and_then(|n| self.picture(m.studio_take.as_ref()?, n));
        let pose = Pose {
            at: on(at),
            tilt: if plain { 0.0 } else { p.tilt },
            opacity: if plain { shown } else { p.opacity },
            shape: p.shape,
            system: picture.as_ref().map(|p| p.hot),
        };
        Some((marks, pose, picture))
    }

    /// The clicks showing at `ms`: where (pixels of a picture that size), and how far along.
    fn clicks(&self, ms: u64, size: (f32, f32)) -> Vec<(f32, f32, f32)> {
        let on = self.track().map(|t| t.clicks_at(ms)).unwrap_or_default();
        on.into_iter().map(|(x, y, k)| (x * size.0, y * size.1, k)).collect()
    }
}

impl Screens {
    /// Lets go of what clips no longer there kept.
    pub(super) fn keep(&mut self, clips: &[Id]) {
        self.targets.retain(|id, _| clips.contains(id));
        self.paths.retain(|id, _| clips.contains(id));
        self.views.retain(|id, _| clips.contains(id));
    }
}

impl SequenceRenderer {
    fn screen_state(&mut self, m: &Media) -> Option<Arc<State>> {
        let screen = m.screen.as_deref()?;
        if let Some(s) = self.screens.of.get(&m.id).filter(|s| s.screen == *screen) {
            return Some(s.clone());
        }
        let state = Arc::new(State::new(m, screen)?);
        self.screens.of.insert(m.id, state.clone());
        // (what follows the pointer may go another way)
        self.screens.paths.clear();
        Some(state)
    }

    /// The time of its medium clip `clip` is at, at `t`.
    fn screen_ms(&self, clip: &Clip, t: u64) -> u64 {
        match clip.angle {
            Some(_) => crate::multicam::picture_source(self.seq(), clip, t).unwrap_or(0),
            None => clip.source_held(t),
        }
    }

    /// What `clip` shows of its screen at `ms` of its medium (`None`: all of it).
    fn screen_view(&mut self, clip: &Clip, m: &Media, ms: f64) -> Option<Rect> {
        if clip.zooms.is_empty() {
            return None;
        }
        let state = self.screen_state(m)?;
        if is_recorded(&clip.zooms, ms) {
            return state.live_view(ms);
        }
        let motion = state.screen.look.as_ref().or(state.screen.live.as_ref()).map_or(0.5, |l| l.zoom_motion);
        let key = (clip.zooms.clone(), (clip.in_ms, clip.out_ms), motion);
        if self.screens.paths.get(&clip.id).is_none_or(|(k, _)| *k != key) {
            let path =
                Path::of(&clip.zooms, key.1, motion, |t| state.live_view(t).or(Some(WHOLE)), |t| state.pointer_at(t));
            self.screens.paths.insert(clip.id, (key, path.map(Arc::new)));
        }
        self.screens.paths.get(&clip.id)?.1.as_ref()?.at(ms)
    }

    /// `clip`'s screen (`picture`, `size` pixels as read) as it's shown at `t`: through its zoom, with
    /// the pointer, clicks and keys over it, and the card around it.
    pub(super) fn screened(
        &mut self,
        clip: &Clip,
        m: &Media,
        t: u64,
        picture: Picture,
        size: (u32, u32),
    ) -> (Picture, (u32, u32), bool) {
        let ms = self.screen_ms(clip, t);
        let view = self.screen_view(clip, m, ms as f64);
        self.screens.views.insert(clip.id, view.unwrap_or(WHOLE));
        let Some(state) = self.screen_state(m) else { return (picture, size, false) };
        let px = (size.0 as f32, size.1 as f32);
        let mut drawing = crate::screen_draw::Drawing { view, ..Default::default() };
        let mut system = None;
        if let Some((marks, pose, art)) = state.pose(m, ms, px) {
            let scale = px.0 / state.inputs.points.0.max(1.0);
            let clicks = if marks.clicks > 0 { state.clicks(ms, px) } else { Vec::new() };
            drawing.sprites = crate::screen_draw::sprites(&marks, &pose, &clicks, px, scale, view);
            system = art;
        }
        if let Some(k) = state.keys.as_ref().filter(|k| k.active_at(ms)) {
            drawing.keys = k.shown(ms, size);
        }
        let mut picture = picture;
        if !drawing.is_none()
            && let Some(from) = self.compositor.as_texture(&picture, size)
            && let Ok(gpu) = crate::compose::shared_gpu()
        {
            let color = state.screen.look.as_ref().map_or(0xFFFF_FFFF, |l| l.pointer_color.obs());
            let art = system.as_ref().map(|p| SystemPicture {
                rgba: &p.rgba,
                side: p.side,
                serial: Arc::as_ptr(p) as usize as u64,
            });
            self.screens.painter.deep = true;
            let target = self.screens.targets.entry(clip.id).or_default();
            let drawn = self.screens.painter.paint(&gpu.device, &gpu.queue, &from, size, &drawing, color, art, target);
            if let Some(drawn) = drawn {
                #[cfg(any(target_os = "macos", target_os = "ios"))]
                if let Picture::Buffer(b) = &picture {
                    self.compositor.keep_until_drawn(b.clone());
                }
                picture = Picture::Texture(drawn);
            }
        }
        if state.screen.framed()
            && let Some((card, size)) = self.card(m, &state.screen, &picture, size)
        {
            return (Picture::Texture(card), size, false);
        }
        (picture, size, false)
    }

    /// `picture` (`size`) with the card its look puts around it: space, what's behind it, round corners
    /// and a shadow. As much larger than it as leaves the picture its own pixels inside, and its size.
    fn card(
        &mut self,
        m: &Media,
        s: &TakeScreen,
        picture: &Picture,
        screen: (u32, u32),
    ) -> Option<(wgpu::Texture, (u32, u32))> {
        let from = self.compositor.as_texture(picture, screen)?;
        let most = crate::compose::shared_gpu().ok()?.device.limits().max_texture_dimension_2d.min(16_384) as f32;
        let (w, h) = (screen.0 as f32, screen.1 as f32);
        let grow = (1.0 / inner_box(m, s).2.max(0.05)).min(most / w.max(h).max(1.0)).max(1.0);
        let size = (even(w * grow), even(h * grow));
        let of = (s.frame, s.backdrop.clone(), size);
        if self.screens.cards.get(&m.id).is_none_or(|c| c.of != of) {
            let mut compositor = Compositor::new(size, s.frame).ok()?;
            compositor.keep_on_gpu(true);
            compositor.set_transparent(s.backdrop.is_none());
            compositor.set_shadow_alone(s.backdrop.is_none());
            if let Some(rgba) = s.backdrop.as_ref().and_then(|b| b.raster(size.0, size.1)) {
                compositor.set_wallpaper(Some((&rgba, size)));
            }
            self.screens.cards.insert(m.id, Card { of, compositor });
        }
        let card = self.screens.cards.get_mut(&m.id)?;
        card.compositor.set_screen(from, screen);
        let frame = Frame {
            screen: &[],
            screen_size: screen,
            view: crate::zoom::View::WHOLE,
            pointer: None,
            pointer_px: 0.0,
            pointer_style: 0,
            click_style: 0,
            clicks: Vec::new(),
            masks: Vec::new(),
            sharpen: 0.0,
        };
        card.compositor.render(&frame);
        Some((card.compositor.target().clone(), size))
    }

    /// What `clip` showed of its screen in the frame being drawn.
    pub(super) fn shown_view(&self, clip: &Clip) -> Option<Rect> {
        self.screens.views.get(&clip.id).copied()
    }

    /// The areas hidden on `clip`'s picture at `t`: its own (shares of its picture), where its zoom
    /// has them now, so they stay on what they hide.
    pub(super) fn hidden_areas(&self, clip: &Clip, t: u64) -> Vec<Rect> {
        let m = media_of(&self.media, clip.media).filter(|m| m.screen.is_some() && clip.content.is_none());
        let Some((m, s)) = m.and_then(|m| Some((m, m.screen.as_deref()?))) else { return clip.hidden.clone() };
        let ms = self.screen_ms(clip, t);
        let taken = s.masks.iter().filter(|k| k.start_ms <= ms && ms < k.end_ms).map(|k| (k.x, k.y, k.w, k.h));
        let view = self.screens.views.get(&clip.id).copied().unwrap_or(WHOLE);
        let inner = inner_box(m, s);
        clip.hidden
            .iter()
            .copied()
            .chain(taken)
            .filter_map(|(x, y, w, h)| {
                let at = |p: (f32, f32)| ((p.0 - view.0) / view.2, (p.1 - view.1) / view.3);
                let ((x0, y0), (x1, y1)) = (at((x, y)), at((x + w, y + h)));
                let (x0, y0, x1, y1) = (x0.max(0.0), y0.max(0.0), x1.min(1.0), y1.min(1.0));
                (x1 > x0 && y1 > y0).then_some((
                    inner.0 + x0 * inner.2,
                    inner.1 + y0 * inner.3,
                    (x1 - x0) * inner.2,
                    (y1 - y0) * inner.3,
                ))
            })
            .collect()
    }

    /// What take's screen `clip` shows at `t`, as a picture of its own: through its zoom, with its
    /// pointer, clicks and keys, its faces hidden as they are on it. Its RGBA bytes and size, and the
    /// areas hidden on it, where they are in it. `None` for another clip, or one that can't be read.
    #[allow(clippy::type_complexity)]
    pub fn screen_still(&mut self, clip: Id, t: u64) -> Option<(Vec<u8>, (u32, u32), Vec<Rect>)> {
        let clip = self.seq.clip(clip)?.clone();
        media_of(&self.media, clip.media).filter(|m| m.screen.is_some())?;
        let (picture, size, _) = self.picture(&clip, t)?;
        let texture = self.compositor.as_texture(&picture, size)?;
        let mut rgba = crate::compose::read_texture(&texture)?;
        let see_through = media_of(&self.media, clip.media)
            .and_then(|m| m.screen.as_ref())
            .is_some_and(|s| s.framed() && s.backdrop.is_none());
        if see_through {
            straight(&mut rgba);
        }
        Some((rgba, (texture.width(), texture.height()), self.hidden_areas(&clip, t)))
    }

    /// The frame at `t` as a picture of its own, at the sequence's size, see-through where nothing covers
    /// it (RGBA, straight alpha). For a renderer made for it: it draws only such pictures from then on.
    pub fn whole_still(&mut self, t: u64) -> Option<(Vec<u8>, (u32, u32))> {
        let fps = self.fps;
        self.export_begin(fps, true).ok()?;
        let texture = self.export_frame(t);
        let mut rgba = crate::compose::read_texture(&texture)?;
        straight(&mut rgba);
        Some((rgba, (texture.width(), texture.height())))
    }

    /// Where the pointer of the take `clip` shows is on the frame at `t` (shares of it).
    pub(super) fn screen_pointer(&mut self, clip: &Clip, m: &Media, t: u64) -> Option<(f32, f32)> {
        let ms = self.screen_ms(clip, t) as f64;
        let at = self.screen_state(m)?.pointer_at(ms)?;
        let v = self.screen_view(clip, m, ms).unwrap_or(WHOLE);
        let p = ((at.0 - v.0) / v.2, (at.1 - v.1) / v.3);
        let laid = self.laid_out(clip, t);
        Some(self.seq().point_seen(laid.as_ref().unwrap_or(clip), m, p, t, v))
    }

    /// The pointer of `clip`'s take on the frame, through the canvas's zooms that follow it: by the
    /// timeline's ms.
    pub(super) fn screen_pointers(&mut self, clip: &Clip, m: &Media) -> Vec<(u64, (f32, f32))> {
        let mut out = Vec::new();
        let zooms = self.seq.zooms.clone();
        for z in zooms.iter().filter(|z| z.focus == crate::edit::Focus::Pointer) {
            let mut t = z.start_ms.max(clip.start_ms);
            while t < z.end_ms.min(clip.end_ms()) {
                if let Some(at) = self.screen_pointer(clip, m, t) {
                    out.push((t, at));
                }
                t += 8;
            }
        }
        out
    }

    // ---------------------------------------------------------------- cameras that shrink

    /// How `clip` is drawn smaller than it's placed at `t`: a camera a zoomed screen's look names, or
    /// what's under one (canvas pixels).
    pub(super) fn shrunk(&mut self, clip: &Clip, center: (f32, f32), t: u64) -> Option<Shrunk> {
        let object = clip.object?;
        let screens: Vec<(Clip, Media)> = self
            .seq
            .pictured_at(t)
            .filter(|c| c.content.is_none() && c.compound.is_none() && !c.zooms.is_empty())
            .filter_map(|c| Some((c, media_of(&self.media, c.media)?)))
            // (asked for each picture of each frame: a clip and its medium are copied only for a screen
            // whose look has this one, or the camera over it)
            .filter(|(_, m)| {
                m.screen.as_ref().and_then(|s| s.look.as_ref()).is_some_and(|l| {
                    l.shrink.contains(&object) || (!l.shrink.is_empty() && self.is_under(object, &l.shrink, t))
                })
            })
            .map(|(c, m)| (c.clone(), m.clone()))
            .collect();
        let (fw, fh) = (self.seq.size.0 as f32, self.seq.size.1 as f32);
        let mut out: Option<Shrunk> = None;
        for (c, m) in screens {
            let Some(s) = m.screen.as_deref() else { continue };
            let Some(look) = &s.look else { continue };
            // the camera it goes with: itself, or one it's under
            let camera = if look.shrink.contains(&object) {
                Some((clip.clone(), center))
            } else {
                self.camera_over(object, &look.shrink, t)
            };
            let Some((camera, middle)) = camera else { continue };
            let ms = self.screen_ms(&c, t) as f64;
            let recorded = is_recorded(&c.zooms, ms) && s.shrinks_as_live();
            let live = recorded.then(|| self.screen_state(&m)).flatten().and_then(|state| {
                let us = state.us(ms);
                crate::take_screen::shrunk(m.studio_take.as_ref()?, object, us)
            });
            let by = match live {
                Some(l) => Shrunk { about: (l.about.0 * fw, l.about.1 * fh), by: l.by },
                None => {
                    let Some(view) = self.screen_view(&c, &m, ms) else { continue };
                    let full = under_way(&c.zooms, ms).map_or(look.zoom_scale, |z| z.scale);
                    let area = camera.shrinks.as_ref().map(|s| s.area);
                    let area = match area {
                        Some(a) => lightair_model::Layout {
                            rotation: a.rotation,
                            ..lightair_model::Layout::boxed(a.x * fw, a.y * fh, a.w * fw, a.h * fh)
                        },
                        None => lightair_model::Layout::boxed(0.0, 0.0, fw, fh),
                    };
                    Shrunk {
                        about: shrink::corner_at(&area, shrink::corner(&area, middle)),
                        by: shrink::factor(shrink::progress(scale_of(view), full), look.shrink_to),
                    }
                }
            };
            // (named by two screens: the one that shrinks it most)
            if by.by < out.map_or(1.0, |o| o.by) {
                out = Some(by);
            }
        }
        out
    }

    /// Whether `object` is under a camera of `named` showing at `t`.
    fn is_under(&self, object: Id, named: &[Id], t: u64) -> bool {
        self.over(object, named, t).is_some()
    }

    /// The camera of `named` showing at `t` that has `object` under it.
    fn over(&self, object: Id, named: &[Id], t: u64) -> Option<&Clip> {
        let under = |c: &&Clip| {
            c.object.is_some_and(|o| named.contains(&o)) && c.shrinks.as_ref().is_some_and(|s| s.with.contains(&object))
        };
        self.seq.pictured_at(t).find(under)
    }

    /// The camera of `named` showing at `t` that has `object` under it, and its middle there.
    fn camera_over(&self, object: Id, named: &[Id], t: u64) -> Option<(Clip, (f32, f32))> {
        let c = self.over(object, named, t)?;
        let (center, _) = self.placement(c, media_of(&self.media, c.media), None, t);
        Some((c.clone(), center))
    }

    // ---------------------------------------------------------------- the canvas's zooms

    /// Whether the canvas's zooms move the cameras too, but those ticked to stay.
    pub(super) fn zooms_move_all(&self) -> bool {
        self.seq.version >= SEQUENCE_VERSION
    }

    /// The cameras (their pictures' places among the frame's) that stay put through the canvas's
    /// zoom at `t`: how much each does, 0 (it moves with the rest) to 1, and how small it is then.
    pub(super) fn staying(&self, cameras: &[(Id, Range<usize>)], t: f64) -> Vec<(Range<usize>, f32, f32)> {
        let Some((_, camera)) = &self.canvas else { return Vec::new() };
        cameras
            .iter()
            .filter_map(|(clip, r)| {
                let (w, k) = camera.stays(self.seq.clip(*clip)?.media, t)?;
                (w > 0.001).then(|| (r.clone(), w, k))
            })
            .collect()
    }

    /// The blur of the canvas's zoom under way at `t` as it says (`None`: none under way, so what
    /// moves is something else's).
    pub(super) fn canvas_blur(&self, t: u64) -> Option<(bool, f32)> {
        if !self.zooms_move_all() || self.seq.zooms_hidden {
            return None;
        }
        let z = self.seq.zooms.iter().take_while(|z| z.start_ms <= t).filter(|z| z.loupe.is_none()).last()?;
        let feel = z.canvas_feel();
        (t < z.end_ms + 2_000).then_some((feel.motion_blur && !feel.instant, feel.shutter))
    }
}

/// Where place `p` goes with the canvas at `view` (its left and top edges, and how far in), on a
/// frame `(ow, oh)`; `stay`: a camera that stays put so much, shrunk so small towards `corner`.
pub(super) fn through(
    p: Place,
    (rx, ry, scale): (f32, f32, f32),
    (ow, oh): (f32, f32),
    stay: Option<(f32, f32, (f32, f32))>,
) -> Place {
    let zoomed = (((p.0.0 - rx * ow) * scale, (p.0.1 - ry * oh) * scale), (p.1.0 * scale, p.1.1 * scale));
    let Some((w, k, corner)) = stay else { return (zoomed.0, zoomed.1, p.2) };
    let stays = ((corner.0 + (p.0.0 - corner.0) * k, corner.1 + (p.0.1 - corner.1) * k), (p.1.0 * k, p.1.1 * k));
    let mix = |a: f32, b: f32| a + (b - a) * w;
    (
        (mix(zoomed.0.0, stays.0.0), mix(zoomed.0.1, stays.0.1)),
        (mix(zoomed.1.0, stays.1.0), mix(zoomed.1.1, stays.1.1)),
        p.2,
    )
}

/// The corner of a frame `(ow, oh)` that `middle` is nearest.
pub(super) fn nearest_corner(middle: (f32, f32), (ow, oh): (f32, f32)) -> (f32, f32) {
    (if middle.0 < ow / 2.0 { 0.0 } else { ow }, if middle.1 < oh / 2.0 { 0.0 } else { oh })
}

/// Where the screen itself is in its picture (shares of it): all of it, or inside the card its look
/// puts around it.
pub(crate) fn inner_box(m: &Media, s: &TakeScreen) -> Rect {
    if !s.framed() || m.width == 0 || m.height == 0 {
        return WHOLE;
    }
    let (w, h) = (m.width as f32, m.height as f32);
    let pad = h * (s.frame.padding + s.frame.inset);
    let (x, y, bw, bh) = fit(w / h, pad, pad, w - 2.0 * pad, h - 2.0 * pad);
    (x / w, y / h, bw / w, bh / h)
}

/// `pics` (one clip's) shrunk.
pub(super) fn shrink_pics(pics: &mut [Pic], by: Shrunk, k: f32) {
    for p in pics {
        let at = by.point((p.center.0 / k, p.center.1 / k));
        p.center = (at.0 * k, at.1 * k);
        p.draw = (p.draw.0 * by.by, p.draw.1 * by.by);
    }
}

/// Premultiplied pixels (RGBA) made straight.
fn straight(rgba: &mut [u8]) {
    for p in rgba.as_chunks_mut::<4>().0.iter_mut().filter(|p| p[3] > 0 && p[3] < 255) {
        let a = p[3] as u32;
        (0..3).for_each(|i| p[i] = (p[i] as u32 * 255 / a).min(255) as u8);
    }
}
