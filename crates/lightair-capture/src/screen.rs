//! Displays, windows and apps (`lightair_model::kinds::SCREEN`): what there is to capture, and
//! captures of them.
//!
//! On macOS through ScreenCaptureKit; on Windows through Windows Graphics Capture, with Desktop
//! Duplication for displays where it isn't there or is asked for (`Backend`). A window's id
//! on Windows is its `HWND`, an app is its executable's full path, and a display's `uuid` is the
//! monitor's device path. A running capture has the window server compose a copy of
//! what it captures every frame, so a host keeps one running only while the capture is shown
//! (on air, in a preview, in a thumbnail) and drops it shortly after nothing does.

use crate::{Error, PixelFormat, Rect, VideoSink};

#[cfg(target_os = "macos")]
use crate::macos::screen as imp;
#[cfg(not(any(target_os = "macos", windows)))]
use crate::other::screen as imp;
#[cfg(windows)]
use crate::win::screen as imp;

/// A display.
#[derive(Debug, Clone, PartialEq)]
pub struct Display {
    /// The display's id while it's connected (`CGDirectDisplayID`).
    pub id: u32,
    /// What settings store (`display`): stays the same across reconnects and restarts.
    pub uuid: String,
    /// "DELL U2720Q": the system's name for it when listed on the main thread (AppKit's
    /// screens are the main thread's); "Built-in Display" or "Display 2" otherwise.
    pub name: String,
    /// Its size in points.
    pub size: (u32, u32),
    /// Its size in pixels, as captured at full resolution.
    pub pixel_size: (u32, u32),
    /// Where it is in the desktop's space, in points (the main display at 0,0).
    pub origin: (f64, f64),
    /// The display with the menu bar.
    pub main: bool,
    pub built_in: bool,
}

/// An app with windows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct App {
    /// What settings store (`app`).
    pub bundle: String,
    pub name: String,
    pub pid: i32,
}

/// A window.
#[derive(Debug, Clone, PartialEq)]
pub struct Window {
    /// What settings store (`window`): the window's id, as long as it's open.
    pub id: u32,
    pub title: String,
    /// The app it belongs to (its bundle id), when it has one.
    pub app: Option<String>,
    pub app_name: Option<String>,
    pub pid: Option<i32>,
    /// Its size in points.
    pub size: (u32, u32),
    pub on_screen: bool,
    /// The window server's layer: 0 for ordinary windows; menus, the Dock and overlays above.
    pub layer: i64,
}

/// Everything there is to capture now.
#[derive(Debug, Clone, Default)]
pub struct Shareable {
    pub displays: Vec<Display>,
    /// On-screen windows, front to back, Lightair's own included (to record Lightair itself).
    pub windows: Vec<Window>,
    /// Apps with windows, Lightair included.
    pub apps: Vec<App>,
}

/// Whether the user has already allowed screen recording (asks nothing).
pub fn access() -> bool {
    imp::access()
}

/// The displays, without asking for screen recording access (Core Graphics; their names from
/// AppKit when called on the main thread). Cheap: fine for a picker to call as it opens.
pub fn displays() -> Vec<Display> {
    imp::displays()
}

/// The height in points of the notch's strip at the top of a display (its UUID or id as text;
/// empty for the main display); 0 for a display without a notch, and off macOS.
pub fn notch(display: &str) -> f64 {
    imp::notch(display)
}

/// The displays, windows and apps there are now. Asks for screen recording access the first
/// time (macOS's prompt) and fails with [`Error::Permission`] until it's given. Blocks until
/// the window server answers: call it off the main thread and off any real-time one.
pub fn shareable() -> Result<Shareable, Error> {
    imp::shareable()
}

/// Where `target` is on the desktop now, in the space the pointer's position is in (macOS: points,
/// Windows: pixels; the main display's corner at 0,0): a window follows as it's moved and resized.
/// `None` once it's gone (the window closed, the display unplugged), and for an app. Cheap, and
/// asks for nothing: fine to call many times a second.
pub fn place(target: &Target) -> Option<Rect> {
    imp::place(target)
}

/// The display `target` is on: itself, an area's, or the one that shows most of a window. `None`
/// when it's gone, and for an app.
pub fn display_of(target: &Target) -> Option<Display> {
    let displays = displays();
    match target {
        Target::Display(wanted) | Target::Area(Area { display: wanted, .. }) => {
            displays.into_iter().find(|d| d.uuid.eq_ignore_ascii_case(wanted) || d.id.to_string() == *wanted)
        }
        Target::App { .. } => None,
        Target::Window(_) => {
            let w = place(target)?;
            let shown = |d: &Display| {
                // (the desktop's space is points on macOS, pixels on Windows)
                let size = if cfg!(windows) { d.pixel_size } else { d.size };
                let across = |a: f64, len: f64, b: f64, most: f64| ((a + len).min(b + most) - a.max(b)).max(0.0);
                across(w.x, w.width, d.origin.0, size.0 as f64) * across(w.y, w.height, d.origin.1, size.1 as f64)
            };
            displays.into_iter().max_by(|a, b| shown(a).total_cmp(&shown(b)))
        }
    }
}

/// How many times a second a display (as in [`Target::Display`]) is drawn at most; `None` when it
/// isn't connected or doesn't say.
pub fn refresh_rate(display: &str) -> Option<f64> {
    imp::refresh_rate(display).filter(|r| *r > 0.0)
}

/// What to capture.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// A whole display, by its UUID (or its `CGDirectDisplayID` as decimal text).
    Display(String),
    /// One window, by its id; it's followed when it moves, and the capture stops when it
    /// closes.
    Window(u32),
    /// Every window of one app (by bundle id), on the display that holds most of them (or the
    /// one given), as they're arranged there.
    App { bundle: String, display: Option<String> },
    /// A part of a display, cropped as it's captured: nothing outside it is ever in a picture.
    Area(Area),
}

/// A part of a display, in the display's own pixels ([`Display::pixel_size`], its top-left
/// corner at 0,0). What's captured is never more than this: its edges are moved in to whole
/// points (macOS) and to even sides, and to the display's own edges.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Area {
    /// The display, as in [`Target::Display`].
    pub display: String,
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

impl Area {
    /// The area's edges (left, top, right, bottom) within a display of `bounds` pixels, each side
    /// a whole number of `step`s from the display's corner and an even number of pixels long;
    /// `None` when nothing's left.
    pub(crate) fn within(&self, bounds: (u32, u32), step: u32) -> Option<(u32, u32, u32, u32)> {
        let step = step.max(1);
        let side = |from: u32, len: u32, most: u32| {
            let a = from.div_ceil(step) * step;
            let b = from.saturating_add(len).min(most) / step * step;
            let long = b.checked_sub(a)? / 2 * 2;
            (long >= 2).then_some((a, a + long))
        };
        let (l, r) = side(self.x, self.width, bounds.0)?;
        let (t, b) = side(self.y, self.height, bounds.1)?;
        Some((l, t, r, b))
    }
}

/// How to capture.
#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    /// The picture's size in pixels; `None` for the target's own at full resolution. The
    /// content is scaled to fit, its shape kept.
    pub size: Option<(u32, u32)>,
    /// Frames a second at most (the capture sends fewer while nothing on screen changes).
    pub fps: u32,
    pub format: PixelFormat,
    /// Draw the pointer into the picture (Lightair draws its own, so usually not).
    pub cursor: bool,
    /// Leave Lightair's own windows out of a display capture.
    pub exclude_own: bool,
    /// macOS, a display: leave the desktop's icons out of the picture (the wallpaper shows).
    pub hide_icons: bool,
    /// macOS, a display: leave the menu bar out of the picture (the wallpaper shows there).
    pub hide_menubar: bool,
    /// macOS, a display with a notch: start the picture just below the notch's strip.
    pub hide_notch: bool,
    /// Pixel buffers the capture may have in flight (3–8): more lets the consumer hold frames
    /// longer before the capture stalls.
    pub queue_depth: u32,
    /// Windows: what captures a display (windows and apps always use Windows Graphics Capture).
    #[cfg(windows)]
    pub backend: Backend,
}

/// Windows: what captures a display.
#[cfg(windows)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Backend {
    /// Windows Graphics Capture where the system has it, Desktop Duplication otherwise.
    #[default]
    Auto,
    /// Windows Graphics Capture only.
    Graphics,
    /// Desktop Duplication only: the display as scanned out, exclusive-fullscreen games that
    /// allow capture included; HDR as [`PixelFormat::RgbaF16`] when that's the format asked for.
    Duplication,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            size: None,
            fps: 60,
            format: PixelFormat::Bgra,
            cursor: false,
            exclude_own: true,
            hide_icons: false,
            hide_menubar: false,
            hide_notch: false,
            queue_depth: 5,
            #[cfg(windows)]
            backend: Backend::Auto,
        }
    }
}

/// A running capture of a display, window or app. Captures until dropped.
pub struct ScreenCapture {
    inner: imp::Stream,
}

impl ScreenCapture {
    /// Starts capturing `target` into `sink`; returns once frames are on their way (or the
    /// window server said no). Asks for screen recording access the first time. Blocks: call it
    /// off the main thread.
    pub fn start(target: &Target, config: &Config, sink: impl VideoSink) -> Result<ScreenCapture, Error> {
        Ok(ScreenCapture { inner: imp::Stream::start(target, config, Box::new(sink))? })
    }

    /// Changes size, frame rate, format, pointer or queue depth without stopping (the target
    /// and the `exclude_own`, `hide_*` choices stay as started).
    pub fn reconfigure(&self, config: &Config) -> Result<(), Error> {
        self.inner.reconfigure(config)
    }

    /// The picture's size in pixels now.
    pub fn size(&self) -> (u32, u32) {
        self.inner.size()
    }
}

impl std::fmt::Debug for ScreenCapture {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScreenCapture").field("size", &self.size()).finish()
    }
}
