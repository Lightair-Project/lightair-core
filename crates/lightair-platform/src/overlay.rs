//! What a window needs to float over the whole computer (Quick Record's bar, dimming, camera
//! bubble, countdown, time pill and card): the app's toolkit makes the window, this gives it what
//! the toolkit can't set. Above everything, on every Space, see-through, click-through or not, never
//! taking the focus of the app in front, never in a capture, not in window switchers.
//!
//! Also what picking a target needs: the displays with their notches ([`displays`]) and the
//! ordinary window under the pointer ([`WindowFinder`]).
//!
//! Places are in the platform's desktop space with the origin at the main display's top left, y
//! down, as `input::pointer` gives them: points on macOS, pixels on Windows (in a process that is
//! per-monitor DPI aware, as Lightair is).
//!
//! Main thread only.

use std::ffi::c_void;

#[cfg(target_os = "macos")]
#[path = "overlay_mac.rs"]
mod imp;
#[cfg(windows)]
#[path = "overlay_win.rs"]
mod imp;
#[cfg(not(any(target_os = "macos", windows)))]
#[path = "overlay_other.rs"]
mod imp;

#[cfg(any(target_os = "macos", windows))]
pub(crate) use imp::{Handle as NativeHandle, own_at};
#[cfg(target_os = "macos")]
pub(crate) use imp::{from_appkit, notch};

/// A rectangle on the desktop (see the module for its units).
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Frame {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

impl Frame {
    pub fn new(x: f64, y: f64, w: f64, h: f64) -> Frame {
        Frame { x, y, w, h }
    }

    pub fn contains(&self, x: f64, y: f64) -> bool {
        x >= self.x && y >= self.y && x < self.x + self.w && y < self.y + self.h
    }

    pub fn overlaps(&self, other: &Frame) -> bool {
        self.x < other.x + other.w
            && other.x < self.x + self.w
            && self.y < other.y + other.h
            && other.y < self.y + self.h
    }
}

/// A window of this app's, from its raw window handle. It doesn't keep the window open; once it has
/// closed, everything here does nothing.
#[derive(Clone)]
pub struct Handle(pub(crate) imp::Handle);

impl Handle {
    /// From raw-window-handle: `AppKitWindowHandle::ns_view` (an `NSWindow` is fine too), or
    /// `Win32WindowHandle::hwnd`. `None` for a null pointer, off the main thread, or for a view
    /// in no window.
    ///
    /// # Safety
    /// `raw` is null or a live `NSView` or `NSWindow` (macOS), or a window handle of this process
    /// (Windows).
    pub unsafe fn new(raw: *mut c_void) -> Option<Handle> {
        unsafe { imp::Handle::new(raw) }.map(Handle)
    }
}

/// What an overlay stays above.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Above {
    /// Other apps' windows, the Dock and the menu bar, but under open menus (the icon's own too).
    #[default]
    Apps,
    /// Menus and system pop-ups too. Windows has one such layer, so it's the same as `Apps` there.
    Everything,
}

/// How an overlay behaves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Options {
    pub above: Above,
    /// Which overlay is in front of which (0 to 15, more is in front). macOS keeps this order; on
    /// Windows the one shown or raised last is in front.
    pub order: u8,
    /// Clicks go to what's under it.
    pub click_through: bool,
    /// Whether it may have the keyboard (Return and Esc in the bar). The app in front stays in
    /// front on macOS; on Windows a click on it, or [`Overlay::focus`], brings it to the front.
    pub keys: bool,
    /// Whether captures see it. Off: it's in no screen recording, Lightair's or anyone else's.
    pub captured: bool,
    /// The system's own shadow round what's drawn (macOS).
    pub shadow: bool,
}

impl Default for Options {
    fn default() -> Options {
        Options { above: Above::Apps, order: 0, click_through: false, keys: false, captured: false, shadow: false }
    }
}

/// A window made into an overlay. Dropping it leaves the window as it is.
pub struct Overlay {
    imp: imp::Overlay,
}

impl Overlay {
    /// Makes the window an overlay. Call it once, before the window is shown (`show: false`),
    /// and outside the toolkit's own update: the system may call the window back from in here.
    /// `None` when the window is gone, or where there are no overlays (not macOS or Windows).
    pub fn new(window: &Handle, options: Options) -> Option<Overlay> {
        imp::Overlay::new(&window.0, options).map(|imp| Overlay { imp })
    }

    /// Whether captures leave it out as asked. `false` on Windows before 10 version 2004, which can only
    /// black it out: there it's left as it is, so hide it while its display is recorded.
    pub fn uncaptured(&self) -> bool {
        self.imp.uncaptured()
    }

    /// Lets clicks through to what's under it, or takes them.
    pub fn set_click_through(&self, through: bool) {
        self.imp.set_click_through(through)
    }

    /// Moves and sizes it, over the menu bar too.
    pub fn place(&self, frame: Frame) {
        self.imp.place(frame)
    }

    /// Shows it in front of the overlays of its order, without taking the focus.
    pub fn show(&self) {
        self.imp.show()
    }

    pub fn hide(&self) {
        self.imp.hide()
    }

    /// Gives it the keyboard (with [`Options::keys`]), shown first if it wasn't.
    pub fn focus(&self) {
        self.imp.focus()
    }
}

/// A display.
#[derive(Debug, Clone, PartialEq)]
pub struct Display {
    /// The id its capture takes (`lightair_capture::screen::Display::uuid`, which also has its name).
    pub id: String,
    pub frame: Frame,
    /// `frame` without the menu bar and the Dock, or the taskbar.
    pub work: Frame,
    /// Pixels to a point.
    pub scale: f64,
    /// Where the notch is, on a display with one.
    pub notch: Option<Frame>,
    /// The one with the menu bar or the main taskbar.
    pub main: bool,
}

/// The connected displays, the main one first.
pub fn displays() -> Vec<Display> {
    let mut all = imp::displays();
    all.sort_by_key(|d| !d.main);
    all
}

/// Another app's window.
#[derive(Debug, Clone, PartialEq)]
pub struct Window {
    /// The id its capture takes (`lightair_capture::screen::Window::id`).
    pub id: u32,
    /// Empty when it has none, or on macOS without the screen recording permission.
    pub title: String,
    /// The app's name.
    pub app: String,
    /// The app as captures name it: its bundle id (macOS), its program's full path (Windows).
    pub app_id: Option<String>,
    pub pid: i32,
    pub frame: Frame,
}

/// Finds the window under the pointer. Made for every pointer move: keep one while picking and
/// drop it after. On macOS it looks at a list of the windows made up to 300 ms before, and never
/// waits for a new one while the pointer keeps moving.
#[derive(Default)]
pub struct WindowFinder {
    imp: imp::WindowFinder,
}

impl WindowFinder {
    pub fn new() -> WindowFinder {
        WindowFinder::default()
    }

    /// The topmost ordinary window at a point, `None` over the bare desktop. Never this app's own
    /// windows (an overlay under the pointer is looked through), the Dock, the menu bar, the taskbar or
    /// the desktop, nor slivers under 40 across (tooltips, status lines).
    pub fn at(&mut self, x: f64, y: f64) -> Option<Window> {
        self.imp.at(x, y)
    }
}

/// The least a window measures each way to count as one.
#[cfg(any(target_os = "macos", windows))]
const SMALLEST: f64 = 40.0;
