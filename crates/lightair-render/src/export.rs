//! A take (or an ordinary recording) and its edit, rendered: its frames for the Editor's preview
//! (the sequence's export makes files: [`crate::seqrender`]).

use std::path::{Path, PathBuf};

use lightair_store::input_log::Log;

use crate::compose::{Compositor, Frame};
use crate::edit::Edit;
use crate::media::{self, Decoder, MediaError, Probe};
use crate::pointer::Track;
use crate::timeline;
use crate::zoom::Camera;

/// What's rendered: the screen's video, the audio to mix, and the input log (takes).
#[derive(Debug, Clone)]
pub struct Source {
    pub video: PathBuf,
    pub audio: Vec<PathBuf>,
    pub log: Option<PathBuf>,
}

/// A studio_take's screen among its videos (`studio_take.json`'s `video`): the one whose `kind` is "screen".
/// Takes from before `kind` was written only say it in their name ("Screen", "Screen 2").
pub fn studio_take_screen<'a>(videos: &[&'a serde_json::Value]) -> Option<&'a serde_json::Value> {
    match videos.iter().any(|v| v.get("kind").is_some()) {
        true => videos.iter().find(|v| v["kind"] == "screen").copied(),
        false => videos.iter().find(|v| v["name"].as_str().is_some_and(|n| n.starts_with("Screen"))).copied(),
    }
}

/// Whose sound a studio_take's stem `file` is: its mixer track's name (`studio_take.json`'s `audio_tracks`).
/// Takes from before that was written only say it in the file's name ("Audio - Mic.wav").
pub fn studio_take_track_name(studio_take: &serde_json::Value, file: &Path) -> String {
    let file_name = file.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    if let Some(tracks) = studio_take["audio_tracks"].as_array()
        && let Some(name) =
            tracks.iter().find(|t| t["file"].as_str() == Some(file_name.as_str())).and_then(|t| t["name"].as_str())
    {
        return name.to_string();
    }
    let stem = file.file_stem().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    stem.strip_prefix("Audio - ").unwrap_or(&stem).to_string()
}

/// A raw recording's sound files that aren't a track's (`take.json`'s `audio_tracks` with a
/// `role` of "bus", "mix" or "master"): kept in the take, never played with its tracks. Each
/// with its strip's name.
pub fn raw_extra_sounds(take: &serde_json::Value, folder: &Path) -> Vec<(PathBuf, String)> {
    take["audio_tracks"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|t| t["role"].as_str().is_some_and(|r| r != "track"))
        .filter_map(|t| Some((folder.join(t["file"].as_str()?), t["name"].as_str().unwrap_or("Sound").to_string())))
        .collect()
}

impl Source {
    /// A raw recording's folder: its screen (else its camera), its tracks' sound files and its
    /// input log (from take.json; its bus, mix and master files aren't among them:
    /// [`raw_extra_sounds`]). `None` when it recorded neither.
    pub fn of_studio_take(folder: &Path) -> Option<Source> {
        let studio_take: serde_json::Value =
            serde_json::from_slice(&std::fs::read(folder.join("take.json")).ok()?).ok()?;
        let videos: Vec<&serde_json::Value> = studio_take["video"].as_array()?.iter().collect();
        // its screen, else its camera (a raw recording's other pictures, a browser source or a
        // video, are objects of the scene, not the take's main picture; older takes said no kind)
        let video = studio_take_screen(&videos)
            .or_else(|| videos.iter().find(|v| v.get("kind").is_none_or(|k| k == "camera")).copied())?;
        let audio = studio_take["audio"]
            .as_array()
            .map(|a| a.iter().filter_map(|f| f.as_str().map(|f| folder.join(f))).collect())
            .unwrap_or_default();
        let log = folder.join("input.bin");
        Some(Source { video: folder.join(video["file"].as_str()?), audio, log: log.exists().then_some(log) })
    }
}

/// A source and its edit, ready to draw.
pub struct Renderer {
    pub source: Source,
    pub probe: Probe,
    edit: Edit,
    camera: Camera,
    pointer: Option<Track>,
    /// The keys pressed, drawn over the result (`None`: off or no keys recorded).
    keys: Option<crate::keycaps::Track>,
    compositor: Compositor,
    /// The size the screen is decoded at (enough for a 2× zoom of its box).
    decode_size: (u32, u32),
    /// Subtitles to add to exports (a SubRip file).
    pub subtitles: Option<PathBuf>,
    /// The screen read in time order (as a clip in a sequence).
    stream: Option<crate::media::Stream>,
    /// The frame rate being drawn at (the motion blur shutter is a share of a frame's time).
    fps: f64,
}

fn even(v: f32) -> u32 {
    ((v.round() as u32).max(2)) & !1
}

impl Renderer {
    pub fn new(source: Source, edit: &Edit) -> Result<Renderer, MediaError> {
        let probe = media::probe(&source.video)?;
        let log = source.log.as_ref().and_then(|p| Log::read(p).ok());
        let pointer = log
            .as_ref()
            .map(|l| Track::build_with(l, probe.duration_ms, &edit.pointer).with_hidden(&edit.pointer_hidden));
        let keys = Self::keys_of(log.as_ref(), edit);
        let mut compositor = Compositor::new(edit.size, edit.look).map_err(MediaError::Failed)?;
        Self::set_picture(&mut compositor, edit);
        let aspect = probe.width as f32 / probe.height.max(1) as f32;
        let bx = compositor.screen_box(aspect);
        let k = ((bx.2 * 2.0) / probe.width as f32).min(1.0);
        let decode_size = (even(probe.width as f32 * k), even(probe.height as f32 * k));
        let camera = Self::camera_of(edit, &probe, pointer.as_ref());
        Ok(Renderer {
            source,
            probe,
            edit: edit.clone(),
            camera,
            pointer,
            keys,
            compositor,
            decode_size,
            subtitles: None,
            stream: None,
            fps: 30.0,
        })
    }

    fn keys_of(log: Option<&Log>, edit: &Edit) -> Option<crate::keycaps::Track> {
        let log = log.filter(|_| edit.keys.on)?;
        Some(crate::keycaps::Track::build(&crate::keycaps::events_of(log), &edit.keys, &edit.keys_hidden))
    }

    /// The backdrop (a colour, a gradient or a picture: the edit's background) drawn once to
    /// cover the result, at most 2560 wide, and given to the compositor to draw behind the
    /// screen.
    fn set_picture(compositor: &mut Compositor, edit: &Edit) {
        let Some(bg) = edit.backdrop_now() else { return };
        let (w, h) = (edit.size.0.max(2) as f32, edit.size.1.max(2) as f32);
        let k = (2560.0 / w.max(h)).min(1.0);
        let size = (((w * k) as u32).max(2), ((h * k) as u32).max(2));
        if let Some(rgba) = bg.raster(size.0, size.1) {
            compositor.set_wallpaper(Some((&rgba, size)));
        }
    }

    fn camera_of(edit: &Edit, probe: &Probe, pointer: Option<&Track>) -> Camera {
        Camera::build_with(&edit.zooms, probe.duration_ms, &edit.zoom_feel, |t| {
            pointer.and_then(|p| p.at(t, 1.0)).map(|p| (p.x, p.y))
        })
    }

    /// The edit it draws.
    pub fn edit(&self) -> &Edit {
        &self.edit
    }

    /// Takes changed zooms (only the camera is made again).
    pub fn set_zooms(&mut self, zooms: &[crate::edit::Zoom]) {
        self.edit.zooms = zooms.to_vec();
        self.camera = Self::camera_of(&self.edit, &self.probe, self.pointer.as_ref());
    }

    pub fn duration_ms(&self) -> u64 {
        timeline::duration_ms(&self.edit)
    }

    /// Where a point of the result (pixels) is on the screen (fractions) at result time `t_ms`,
    /// through that moment's zoom; `None` off the screen.
    pub fn screen_point(&self, px: (f32, f32), t_ms: u64) -> Option<(f32, f32)> {
        let aspect = self.probe.width as f32 / self.probe.height.max(1) as f32;
        let bx = self.compositor.screen_box(aspect);
        let (fx, fy) = ((px.0 - bx.0) / bx.2, (px.1 - bx.1) / bx.3);
        if !(0.0..=1.0).contains(&fx) || !(0.0..=1.0).contains(&fy) {
            return None;
        }
        let s = timeline::source_at(&self.edit, t_ms)?;
        let (vx, vy, vw, vh) = self.camera.at(s).rect();
        Some((vx + fx * vw, vy + fy * vh))
    }

    fn compose(&mut self, screen: &[u8], source_ms: u64) -> Vec<u8> {
        let aspect = self.probe.width as f32 / self.probe.height.max(1) as f32;
        let bx = self.compositor.screen_box(aspect);
        let p = &self.edit.pointer;
        // the pointer's size: Lightair's 22-point pointer, on a screen as wide as the box
        let pointer_px = 22.0 * p.size * bx.2 / 1512.0;
        let (pointer, clicks) = match (&self.pointer, p.hidden) {
            (Some(t), false) => (t.at(source_ms, bx.2), t.clicks_at(source_ms)),
            _ => (None, Vec::new()),
        };
        let view = self.camera.at(source_ms);
        // motion blur: the camera and pointer through the shutter, only while they move
        let look = self.edit.look;
        let blur = crate::motion_blur::plan(
            crate::motion_blur::Shutter { on: look.motion_blur && !self.edit.zoom_feel.instant, degrees: look.shutter },
            self.fps,
            source_ms as f64,
            bx,
            &|t| self.camera.at_f(t),
            &|t| match (&self.pointer, p.hidden) {
                (Some(tr), false) => tr.at_f(t, bx.2),
                _ => None,
            },
        );
        let masks = self
            .edit
            .masks
            .iter()
            .filter(|m| m.start_ms <= source_ms && source_ms < m.end_ms)
            .map(|m| (m.x, m.y, m.w, m.h))
            .collect();
        let frame = Frame {
            screen,
            screen_size: self.decode_size,
            view,
            masks,
            // zoomed in, the screen's pixels are larger: sharpened back
            sharpen: ((view.scale - 1.0) * 0.6).clamp(0.0, 0.6),
            pointer,
            pointer_px,
            pointer_style: p.style,
            click_style: p.clicks,
            clicks,
        };
        let mut out = self.compositor.render_with_blur(&frame, blur.as_ref());
        // the keys pressed, over the result (not zoomed with the screen)
        if let Some(k) = self.keys.as_ref().filter(|k| k.active_at(source_ms)) {
            crate::keycaps::blend_over(&mut out, self.edit.size, &k.shown(source_ms, self.edit.size));
        }
        out
    }

    /// The result's frame at `t_ms` (result time), RGBA at the edit's size.
    pub fn frame_at(&mut self, t_ms: u64) -> Result<Vec<u8>, MediaError> {
        let s = timeline::source_at(&self.edit, t_ms.min(self.duration_ms().saturating_sub(1))).unwrap_or(0);
        let screen = media::frame_at(&self.source.video, s, self.decode_size)?;
        Ok(self.compose(&screen, s))
    }

    /// The frame at source time `s` (no cuts: a studio_take as a clip in a sequence), reading the
    /// screen in time order.
    pub fn source_frame(&mut self, s: u64, fps: f64) -> Option<Vec<u8>> {
        self.source_frame_hiding(s, fps, None)
    }

    /// [`Renderer::source_frame`] with what `hide` says hidden on the screen before its look is
    /// drawn round it (nothing when it can't be).
    pub(crate) fn source_frame_hiding(
        &mut self,
        s: u64,
        fps: f64,
        hide: Option<&crate::face_blur::Hide>,
    ) -> Option<Vec<u8>> {
        self.fps = fps;
        if self.stream.is_none() {
            self.stream = Some(crate::media::Stream::new(&self.source.video, self.decode_size, fps));
        }
        let mut screen = self.stream.as_mut()?.frame(s)?.to_vec();
        if let Some(hide) = hide {
            let scale = self.decode_size.0 as f32 / self.probe.width.max(1) as f32;
            screen = crate::face_blur::hidden_bytes(&screen, self.decode_size, hide, scale.min(1.0)).ok()?;
        }
        Some(self.compose(&screen, s))
    }

    /// The result's frame size.
    pub fn size(&self) -> (u32, u32) {
        self.edit.size
    }

    /// The result from `from_ms` at `fps`: `each(result_ms, rgba)` for every frame, until it
    /// returns false or the result ends.
    pub fn frames(
        &mut self,
        from_ms: u64,
        fps: f64,
        mut each: impl FnMut(u64, Vec<u8>) -> bool,
    ) -> Result<(), MediaError> {
        self.fps = fps;
        let total = self.duration_ms();
        let first = (from_ms as f64 * fps / 1000.0).floor() as u64;
        let frames = (total as f64 * fps / 1000.0).ceil() as u64;
        let start = timeline::source_at(&self.edit, from_ms).unwrap_or(0);
        let mut dec = Decoder::open(&self.source.video, start, fps, self.decode_size)?;
        let mut current = Vec::new();
        let mut have = false;
        for i in first..frames {
            let t = (i as f64 * 1000.0 / fps) as u64;
            let Some(s) = timeline::source_at(&self.edit, t) else { break };
            // a long cut: start reading again from there rather than through it
            if s > dec.next_ms() + 10_000 {
                dec = Decoder::open(&self.source.video, s, fps, self.decode_size)?;
                have = false;
            }
            while !have || dec.next_ms() <= s {
                if !dec.next(&mut current) {
                    break;
                }
                have = true;
            }
            if !have {
                break;
            }
            let rgba = self.compose(&current, s);
            if !each(t, rgba) {
                return Ok(());
            }
        }
        Ok(())
    }
}
