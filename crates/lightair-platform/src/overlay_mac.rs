//! Overlays with AppKit, windows under a point from the window server's list.

use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use objc2::rc::{Retained, Weak, autoreleasepool};
use objc2::runtime::{AnyObject, NSObject};
use objc2::{ClassType, MainThreadMarker, msg_send};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSColor, NSPanel, NSRunningApplication, NSScreen, NSView, NSWindow,
    NSWindowAnimationBehavior, NSWindowCollectionBehavior, NSWindowSharingType, NSWindowStyleMask,
};
use objc2_foundation::{NSArray, NSDictionary, NSNumber, NSPoint, NSRect, NSSize, NSString, ns_string};

use super::{Above, Display, Frame, Options, SMALLEST, Window};

/// The main display's height, for turning AppKit's places (from the bottom left) into ours.
fn main_height(mtm: MainThreadMarker) -> f64 {
    // (the first screen is the one with the menu bar, whose bottom left is AppKit's origin)
    NSScreen::screens(mtm).firstObject().map_or(0.0, |s| s.frame().size.height)
}

/// An AppKit rectangle as a [`Frame`].
pub(crate) fn from_appkit(mtm: MainThreadMarker, r: NSRect) -> Frame {
    Frame::new(r.origin.x, main_height(mtm) - r.origin.y - r.size.height, r.size.width, r.size.height)
}

#[derive(Clone)]
pub struct Handle {
    window: Weak<NSWindow>,
    view: Option<Weak<NSView>>,
}

impl Handle {
    pub unsafe fn new(raw: *mut c_void) -> Option<Handle> {
        MainThreadMarker::new()?;
        // (the caller's word: a live object)
        let object = unsafe { (raw as *const NSObject).as_ref() }?;
        if let Some(view) = object.downcast_ref::<NSView>() {
            let window = view.window()?;
            return Some(Handle { window: Weak::from_retained(&window), view: Some(Weak::new(view)) });
        }
        let window = object.downcast_ref::<NSWindow>()?;
        Some(Handle { window: Weak::new(window), view: None })
    }

    /// The view given, or its window's own.
    pub fn view(&self) -> Option<Retained<NSView>> {
        match &self.view {
            Some(view) => view.load(),
            None => self.window.load()?.contentView(),
        }
    }
}

pub struct Overlay {
    window: Weak<NSWindow>,
    keys: bool,
    uncaptured: bool,
}

impl Overlay {
    pub fn new(handle: &Handle, options: Options) -> Option<Overlay> {
        MainThreadMarker::new()?;
        let window = handle.window.load()?;
        // A titled window has round corners and is kept out of the menu bar, even without its title
        // bar showing. Only a panel can be clicked without its app coming to the front.
        let panel = window.downcast_ref::<NSPanel>();
        let mask = if panel.is_some() { NSWindowStyleMask::NonactivatingPanel } else { NSWindowStyleMask::Borderless };
        if window.styleMask() != mask {
            let frame = window.frame();
            let first = window.firstResponder();
            window.setStyleMask(mask);
            window.setFrame_display(frame, false);
            window.makeFirstResponder(first.as_deref());
        }
        if let Some(panel) = panel {
            panel.setBecomesKeyOnlyIfNeeded(!options.keys);
            panel.setFloatingPanel(true);
        } else {
            tracing::warn!("an overlay that isn't a panel: a click on it brings Lightair to the front");
        }
        window.setOpaque(false);
        window.setBackgroundColor(Some(&NSColor::clearColor()));
        window.setHasShadow(options.shadow);
        window.setHidesOnDeactivate(false);
        window.setCanHide(false);
        window.setExcludedFromWindowsMenu(true);
        window.setAnimationBehavior(NSWindowAnimationBehavior::None);
        window.setIgnoresMouseEvents(options.click_through);
        window.setCollectionBehavior(
            NSWindowCollectionBehavior::CanJoinAllSpaces
                | NSWindowCollectionBehavior::Stationary
                | NSWindowCollectionBehavior::IgnoresCycle
                | NSWindowCollectionBehavior::FullScreenAuxiliary
                | NSWindowCollectionBehavior::CanJoinAllApplications,
        );
        // (the menu bar is 24 and its icons 25, open menus 101; 1000 is the screen saver's)
        let level = match options.above {
            Above::Apps => 26,
            Above::Everything => 1000,
        };
        window.setLevel(level + options.order.min(15) as isize);
        window.setSharingType(if options.captured { NSWindowSharingType::ReadOnly } else { NSWindowSharingType::None });
        Some(Overlay { window: handle.window.clone(), keys: options.keys, uncaptured: !options.captured })
    }

    pub fn uncaptured(&self) -> bool {
        self.uncaptured
    }

    pub fn set_click_through(&self, through: bool) {
        if let Some(window) = self.window.load() {
            window.setIgnoresMouseEvents(through);
        }
    }

    pub fn place(&self, frame: Frame) {
        let (Some(window), Some(mtm)) = (self.window.load(), MainThreadMarker::new()) else { return };
        let y = main_height(mtm) - frame.y - frame.h;
        window.setFrame_display(NSRect::new(NSPoint::new(frame.x, y), NSSize::new(frame.w, frame.h)), true);
    }

    pub fn show(&self) {
        if let Some(window) = self.window.load() {
            window.orderFrontRegardless();
        }
    }

    pub fn hide(&self) {
        if let Some(window) = self.window.load() {
            window.orderOut(None);
        }
    }

    pub fn focus(&self) {
        if let Some(window) = self.window.load() {
            window.orderFrontRegardless();
            if self.keys {
                window.makeKeyWindow();
            }
        }
    }
}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGWindowListCopyWindowInfo(option: u32, relative_to: u32) -> *const c_void;
}
#[link(name = "ColorSync", kind = "framework")]
unsafe extern "C" {
    fn CGDisplayCreateUUIDFromDisplayID(display: u32) -> *const c_void;
}
#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFUUIDCreateString(alloc: *const c_void, uuid: *const c_void) -> *const c_void;
    fn CFRelease(cf: *const c_void);
}

/// A display's UUID as text.
fn uuid(display: u32) -> Option<String> {
    unsafe {
        let uuid = CGDisplayCreateUUIDFromDisplayID(display);
        if uuid.is_null() {
            return None;
        }
        let text = Retained::from_raw(CFUUIDCreateString(std::ptr::null(), uuid) as *mut NSString);
        CFRelease(uuid);
        text.map(|t| t.to_string())
    }
}

/// Where a screen's notch is: between the two parts of the menu bar beside it.
pub(crate) fn notch(mtm: MainThreadMarker, screen: &NSScreen) -> Option<Frame> {
    let height = screen.safeAreaInsets().top;
    let (left, right) = (screen.auxiliaryTopLeftArea(), screen.auxiliaryTopRightArea());
    if height <= 0.0 || left.size.width <= 0.0 || right.size.width <= 0.0 {
        return None;
    }
    let x = left.origin.x + left.size.width;
    let top = screen.frame().origin.y + screen.frame().size.height;
    let rect = NSRect::new(NSPoint::new(x, top - height), NSSize::new(right.origin.x - x, height));
    Some(from_appkit(mtm, rect))
}

pub fn displays() -> Vec<Display> {
    let Some(mtm) = MainThreadMarker::new() else { return Vec::new() };
    let screens = NSScreen::screens(mtm);
    let mut out = Vec::new();
    for (k, screen) in screens.iter().enumerate() {
        let number = screen.deviceDescription().objectForKey(ns_string!("NSScreenNumber"));
        let number = number.and_then(|n| n.downcast::<NSNumber>().ok()).map(|n| n.unsignedIntValue());
        let Some(id) = number.and_then(uuid) else { continue };
        out.push(Display {
            id,
            frame: from_appkit(mtm, screen.frame()),
            work: from_appkit(mtm, screen.visibleFrame()),
            scale: screen.backingScaleFactor(),
            notch: notch(mtm, &screen),
            main: k == 0,
        });
    }
    out
}

/// Whether what a click at a point would hit is a window of ours.
pub(crate) fn own_at(x: f64, y: f64) -> bool {
    let Some(mtm) = MainThreadMarker::new() else { return false };
    let point = NSPoint::new(x, main_height(mtm) - y);
    let number = NSWindow::windowNumberAtPoint_belowWindowWithWindowNumber(point, 0, mtm);
    NSApplication::sharedApplication(mtm).windowWithWindowNumber(number).is_some()
}

/// An app as windows name it: its name and bundle id.
type App = (String, Option<String>);

/// How old a list of the windows gets before a newer one is made, and how old it may be used meanwhile.
const FRESH: Duration = Duration::from_millis(100);
const STALE: Duration = Duration::from_millis(300);

/// The windows as last listed. The window server can take several milliseconds to answer when it's
/// busy, so while the pointer moves a thread of its own asks it.
#[derive(Default)]
pub struct WindowFinder {
    shared: Arc<Shared>,
}

#[derive(Default)]
struct Shared {
    /// The ordinary windows, front to back, and when they were asked for.
    windows: Mutex<(Vec<Window>, Option<Instant>)>,
    /// The apps by process: `None` for one that isn't an ordinary app (the system's own).
    apps: Mutex<HashMap<i32, Option<App>>>,
    listing: AtomicBool,
}

impl WindowFinder {
    pub fn at(&mut self, x: f64, y: f64) -> Option<Window> {
        let age = lock(&self.shared.windows).1.map(|t| t.elapsed());
        if age.is_none_or(|age| age > STALE) {
            self.shared.list();
        } else if age.is_some_and(|age| age > FRESH) && !self.shared.listing.swap(true, Ordering::AcqRel) {
            let shared = self.shared.clone();
            let started = std::thread::Builder::new().name("window list".into()).spawn(move || {
                shared.list();
                shared.listing.store(false, Ordering::Release);
            });
            if started.is_err() {
                self.shared.listing.store(false, Ordering::Release);
            }
        }
        lock(&self.shared.windows).0.iter().find(|w| w.frame.contains(x, y)).cloned()
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

impl Shared {
    fn list(&self) {
        let asked = Instant::now();
        let mut windows = Vec::new();
        let mut apps = lock(&self.apps);
        autoreleasepool(|_| {
            // on screen only (1), without the desktop's own (16)
            let list =
                unsafe { CGWindowListCopyWindowInfo(1 | 1 << 4, 0) } as *mut NSArray<NSDictionary<NSString, AnyObject>>;
            let Some(list) = (unsafe { Retained::from_raw(list) }) else { return };
            let own = std::process::id() as i32;
            for info in list.iter() {
                let number = |key: &NSString| {
                    info.objectForKey(key).and_then(|v| v.downcast::<NSNumber>().ok()).map(|n| n.doubleValue())
                };
                let text = |key: &NSString| {
                    info.objectForKey(key).and_then(|v| v.downcast::<NSString>().ok()).map(|s| s.to_string())
                };
                // (ordinary windows are on layer 0; the Dock, menus and overlays above)
                if number(ns_string!("kCGWindowLayer")) != Some(0.0)
                    || number(ns_string!("kCGWindowAlpha")).is_some_and(|a| a <= 0.0)
                {
                    continue;
                }
                let Some(pid) = number(ns_string!("kCGWindowOwnerPID")).map(|p| p as i32).filter(|p| *p != own) else {
                    continue;
                };
                let Some(id) = number(ns_string!("kCGWindowNumber")) else { continue };
                let Some(bounds) = info.objectForKey(ns_string!("kCGWindowBounds")) else { continue };
                let side = |key: &NSString| -> f64 {
                    let value: Option<Retained<NSNumber>> = unsafe { msg_send![&*bounds, objectForKey: key] };
                    value.map_or(0.0, |v| v.doubleValue())
                };
                let frame = Frame::new(
                    side(ns_string!("X")),
                    side(ns_string!("Y")),
                    side(ns_string!("Width")),
                    side(ns_string!("Height")),
                );
                if frame.w < SMALLEST || frame.h < SMALLEST {
                    continue;
                }
                let Some((app, app_id)) = apps.entry(pid).or_insert_with(|| ordinary_app(pid)).clone() else {
                    continue;
                };
                let title = text(ns_string!("kCGWindowName")).unwrap_or_default();
                windows.push(Window { id: id as u32, title, app, app_id, pid, frame });
            }
        });
        *lock(&self.windows) = (windows, Some(asked));
    }
}

/// The app of a process, when it's an ordinary one (in the Dock).
fn ordinary_app(pid: i32) -> Option<App> {
    let app: Option<Retained<NSRunningApplication>> =
        unsafe { msg_send![NSRunningApplication::class(), runningApplicationWithProcessIdentifier: pid] };
    let app = app?;
    if app.activationPolicy() != NSApplicationActivationPolicy::Regular {
        return None;
    }
    let name = app.localizedName().map(|n| n.to_string()).unwrap_or_default();
    Some((name, app.bundleIdentifier().map(|b| b.to_string())))
}
