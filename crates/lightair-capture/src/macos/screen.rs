//! ScreenCaptureKit: displays, windows and apps, and streams of them.

use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use block2::RcBlock;
use dispatch2::{DispatchQueue, DispatchRetained};
use objc2::rc::Retained;
use objc2::runtime::{AnyClass, AnyObject, ProtocolObject};
use objc2::{AllocAnyThread, DefinedClass, define_class, msg_send};
use objc2_core_foundation::{CFRetained, CFUUID, CGRect};
use objc2_core_graphics::{kCGColorSpaceDisplayP3_PQ, kCGColorSpaceExtendedLinearSRGB, kCGColorSpaceSRGB};
use objc2_core_media::{CMSampleBuffer, CMTime, CMTimeFlags};
use objc2_foundation::{NSArray, NSDictionary, NSError, NSNumber, NSObject, NSObjectProtocol};
use objc2_screen_capture_kit::{
    SCContentFilter, SCDisplay, SCFrameStatus, SCRunningApplication, SCShareableContent, SCStream,
    SCStreamConfiguration, SCStreamDelegate, SCStreamFrameInfoContentRect, SCStreamFrameInfoContentScale,
    SCStreamFrameInfoScaleFactor, SCStreamFrameInfoStatus, SCStreamOutput, SCStreamOutputType, SCWindow,
};
use parking_lot::Mutex;

use super::{Clock, answer, error_text, frame_of};
use crate::screen::{App, Area, Config, Display, Shareable, Target, Window};
use crate::{Error, Rect, VideoSink};

// ------------------------------------------------------------------ Core Graphics

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGPreflightScreenCaptureAccess() -> bool;
    fn CGGetActiveDisplayList(max: u32, displays: *mut u32, count: *mut u32) -> i32;
    fn CGMainDisplayID() -> u32;
    fn CGDisplayIsBuiltin(display: u32) -> u32;
    fn CGDisplayBounds(display: u32) -> CGRect;
    fn CGDisplayCopyDisplayMode(display: u32) -> *mut c_void;
    fn CGDisplayModeGetPixelWidth(mode: *mut c_void) -> usize;
    fn CGDisplayModeGetPixelHeight(mode: *mut c_void) -> usize;
    fn CGDisplayModeGetRefreshRate(mode: *mut c_void) -> f64;
    fn CGDisplayModeRelease(mode: *mut c_void);
    fn CGRectMakeWithDictionaryRepresentation(dict: *const c_void, rect: *mut CGRect) -> bool;
}

#[link(name = "ColorSync", kind = "framework")]
unsafe extern "C" {
    fn CGDisplayCreateUUIDFromDisplayID(display: u32) -> *mut CFUUID;
}

/// ScreenCaptureKit's "the user declined" (`SCStreamErrorUserDeclined`).
const USER_DECLINED: isize = -3801;

pub fn access() -> bool {
    unsafe { CGPreflightScreenCaptureAccess() }
}

/// A display's UUID as text (what settings store).
fn display_uuid(id: u32) -> String {
    let raw = unsafe { CGDisplayCreateUUIDFromDisplayID(id) };
    let Some(uuid) = NonNull::new(raw).map(|p| unsafe { CFRetained::from_raw(p) }) else {
        return String::new();
    };
    CFUUID::new_string(None, Some(&uuid)).map(|s| s.to_string()).unwrap_or_default()
}

/// The displays' names by id, from AppKit's screens (main thread only; empty elsewhere or
/// without AppKit loaded).
fn display_names() -> Vec<(u32, String)> {
    if !super::on_main_thread() {
        return Vec::new();
    }
    let Some(class) = AnyClass::get(c"NSScreen") else {
        return Vec::new();
    };
    objc2::rc::autoreleasepool(|_| unsafe {
        let screens: Option<Retained<NSArray<AnyObject>>> = msg_send![class, screens];
        let Some(screens) = screens else {
            return Vec::new();
        };
        let key = super::ns("NSScreenNumber");
        screens
            .iter()
            .filter_map(|screen| {
                let description: Retained<NSDictionary<AnyObject, AnyObject>> = msg_send![&*screen, deviceDescription];
                let number = description.objectForKey(&key)?;
                let number = number.downcast::<NSNumber>().ok()?;
                let name: Option<Retained<objc2_foundation::NSString>> = msg_send![&*screen, localizedName];
                Some((number.unsignedIntValue(), name?.to_string()))
            })
            .collect()
    })
}

/// The displays connected now.
fn active_ids() -> Vec<u32> {
    let mut ids = [0u32; 32];
    let mut count = 0u32;
    if unsafe { CGGetActiveDisplayList(ids.len() as u32, ids.as_mut_ptr(), &mut count) } != 0 {
        return Vec::new();
    }
    ids[..count as usize].to_vec()
}

/// A display's size in pixels at full resolution (`bounds`: its frame in points).
fn pixel_size(id: u32, bounds: CGRect) -> (u32, u32) {
    unsafe {
        let mode = CGDisplayCopyDisplayMode(id);
        if mode.is_null() {
            return (bounds.size.width as u32, bounds.size.height as u32);
        }
        let size = (CGDisplayModeGetPixelWidth(mode) as u32, CGDisplayModeGetPixelHeight(mode) as u32);
        CGDisplayModeRelease(mode);
        size
    }
}

pub fn displays() -> Vec<Display> {
    let main = unsafe { CGMainDisplayID() };
    let names = display_names();
    active_ids()
        .into_iter()
        .enumerate()
        .map(|(i, id)| {
            let bounds = unsafe { CGDisplayBounds(id) };
            let pixel_size = pixel_size(id, bounds);
            let built_in = unsafe { CGDisplayIsBuiltin(id) } != 0;
            let name = names
                .iter()
                .find(|(n, _)| *n == id)
                .map(|(_, name)| name.clone())
                .unwrap_or_else(|| if built_in { "Built-in Display".into() } else { format!("Display {}", i + 1) });
            Display {
                id,
                uuid: display_uuid(id),
                name,
                size: (bounds.size.width as u32, bounds.size.height as u32),
                pixel_size,
                origin: (bounds.origin.x, bounds.origin.y),
                main: id == main,
                built_in,
            }
        })
        .collect()
}

// ------------------------------------------------------------------ shareable content

/// What ScreenCaptureKit can capture now (`on_screen`: only windows on screen).
/// (`desktop`: with the desktop's own windows, the icons' among them.)
fn content(on_screen: bool, desktop: bool) -> Result<Retained<SCShareableContent>, Error> {
    let got = answer("the shareable content", |tx| {
        let block = RcBlock::new(move |content: *mut SCShareableContent, error: *mut NSError| {
            let got = match unsafe { Retained::retain(content) } {
                Some(content) => Ok(content),
                None => Err(unsafe { error.as_ref() }
                    .map(|e| (e.code(), error_text(e)))
                    .unwrap_or((0, "no content".into()))),
            };
            let _ = tx.send(got);
        });
        unsafe {
            SCShareableContent::getShareableContentExcludingDesktopWindows_onScreenWindowsOnly_completionHandler(
                !desktop, on_screen, &block,
            )
        };
    })?;
    got.map_err(|(code, text)| {
        if code == USER_DECLINED || !access() {
            Error::Permission(format!("screen recording: {text}"))
        } else {
            Error::Failed(text)
        }
    })
}

fn own_pid() -> i32 {
    std::process::id() as i32
}

fn app_of(app: &SCRunningApplication) -> App {
    unsafe {
        App {
            bundle: app.bundleIdentifier().to_string(),
            name: app.applicationName().to_string(),
            pid: app.processID(),
        }
    }
}

fn window_of(window: &SCWindow) -> Window {
    unsafe {
        let owner = window.owningApplication();
        let frame = window.frame();
        Window {
            id: window.windowID(),
            title: window.title().map(|t| t.to_string()).unwrap_or_default(),
            app: owner.as_ref().map(|a| a.bundleIdentifier().to_string()).filter(|b| !b.is_empty()),
            app_name: owner.as_ref().map(|a| a.applicationName().to_string()),
            pid: owner.as_ref().map(|a| a.processID()),
            size: (frame.size.width as u32, frame.size.height as u32),
            on_screen: window.isOnScreen(),
            layer: window.windowLayer() as i64,
        }
    }
}

pub fn shareable() -> Result<Shareable, Error> {
    let content = content(true, false)?;
    let windows = unsafe { content.windows() }.iter().map(|w| window_of(&w)).collect();
    let mut apps: Vec<App> =
        unsafe { content.applications() }.iter().map(|a| app_of(&a)).filter(|a| !a.bundle.is_empty()).collect();
    apps.sort_by_key(|a| a.name.to_lowercase());
    Ok(Shareable { displays: displays(), windows, apps })
}

// ------------------------------------------------------------------ the stream's output

pub struct Ivars {
    sink: Mutex<Box<dyn VideoSink>>,
    /// The stream's clock, once it's made (its frames' times are on it).
    clock: OnceLock<Clock>,
    /// False once the handle is dropped: frames still in flight are let go.
    alive: AtomicBool,
    /// The last frame's size, packed (width << 32 | height).
    size: AtomicU64,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements, and Output doesn't implement Drop.
    #[unsafe(super(NSObject))]
    #[ivars = Ivars]
    struct Output;

    unsafe impl NSObjectProtocol for Output {}

    unsafe impl SCStreamOutput for Output {
        #[unsafe(method(stream:didOutputSampleBuffer:ofType:))]
        fn did_output(&self, _stream: &SCStream, sample: &CMSampleBuffer, kind: SCStreamOutputType) {
            if kind == SCStreamOutputType::Screen {
                self.picture(sample);
            }
        }
    }

    unsafe impl SCStreamDelegate for Output {
        #[unsafe(method(stream:didStopWithError:))]
        fn did_stop(&self, _stream: &SCStream, error: &NSError) {
            self.stopped(&error_text(error));
        }
    }
);

impl Output {
    fn new(sink: Box<dyn VideoSink>) -> Retained<Output> {
        let this = Output::alloc().set_ivars(Ivars {
            sink: Mutex::new(sink),
            clock: OnceLock::new(),
            alive: AtomicBool::new(true),
            size: AtomicU64::new(0),
        });
        unsafe { msg_send![super(this), init] }
    }

    fn stopped(&self, reason: &str) {
        let ivars = self.ivars();
        if ivars.alive.swap(false, Ordering::AcqRel) {
            ivars.sink.lock().stopped(reason);
        }
    }

    fn picture(&self, sample: &CMSampleBuffer) {
        let ivars = self.ivars();
        if !ivars.alive.load(Ordering::Acquire) {
            return;
        }
        let info = FrameInfo::of(sample);
        match info.status {
            Some(SCFrameStatus::Complete) | None => {}
            Some(SCFrameStatus::Stopped) => return self.stopped("the capture ended"),
            // nothing changed, the display is asleep, or the stream is starting: no picture
            Some(_) => return,
        }
        let Some(mut frame) = frame_of(sample, ivars.clock.get()) else {
            return;
        };
        frame.content = info.content;
        frame.content_scale = info.content_scale;
        frame.scale = info.scale;
        ivars.size.store((frame.size.0 as u64) << 32 | frame.size.1 as u64, Ordering::Relaxed);
        ivars.sink.lock().frame(frame);
    }
}

/// What ScreenCaptureKit says about a frame (its attachments).
struct FrameInfo {
    status: Option<SCFrameStatus>,
    content: Option<Rect>,
    content_scale: Option<f64>,
    scale: Option<f64>,
}

impl FrameInfo {
    fn of(sample: &CMSampleBuffer) -> FrameInfo {
        let mut info = FrameInfo { status: None, content: None, content_scale: None, scale: None };
        let Some(attachments) = (unsafe { sample.sample_attachments_array(false) }) else {
            return info;
        };
        // (a CFArray of CFDictionaries is an NSArray of NSDictionaries, toll-free)
        let attachments: &NSArray<NSDictionary<AnyObject, AnyObject>> =
            unsafe { &*(CFRetained::as_ptr(&attachments).as_ptr() as *const _) };
        let Some(first) = attachments.firstObject() else {
            return info;
        };
        let number =
            |key: &objc2_foundation::NSString| first.objectForKey(key).and_then(|v| v.downcast::<NSNumber>().ok());
        unsafe {
            info.status = number(SCStreamFrameInfoStatus).map(|n| SCFrameStatus(n.integerValue()));
            info.scale = number(SCStreamFrameInfoScaleFactor).map(|n| n.doubleValue());
            info.content_scale = number(SCStreamFrameInfoContentScale).map(|n| n.doubleValue());
            if let Some(rect) = first.objectForKey(SCStreamFrameInfoContentRect) {
                let mut r = CGRect::default();
                let dict = Retained::as_ptr(&rect) as *const c_void;
                if CGRectMakeWithDictionaryRepresentation(dict, &mut r) {
                    info.content =
                        Some(Rect { x: r.origin.x, y: r.origin.y, width: r.size.width, height: r.size.height });
                }
            }
        }
        info
    }
}

// ------------------------------------------------------------------ streams

/// The display a target names: by UUID, or by id as decimal text.
fn find_display(content: &SCShareableContent, wanted: &str) -> Option<Retained<SCDisplay>> {
    let by_id = wanted.parse::<u32>().ok();
    unsafe { content.displays() }.iter().find(|d| {
        let id = unsafe { d.displayID() };
        by_id == Some(id) || display_uuid(id).eq_ignore_ascii_case(wanted)
    })
}

fn main_display(content: &SCShareableContent) -> Option<Retained<SCDisplay>> {
    let main = unsafe { CGMainDisplayID() };
    let displays = unsafe { content.displays() };
    displays.iter().find(|d| unsafe { d.displayID() } == main).or_else(|| displays.firstObject())
}

/// How much of `a` lies within `b`.
fn overlap(a: CGRect, b: CGRect) -> f64 {
    let w = (a.origin.x + a.size.width).min(b.origin.x + b.size.width) - a.origin.x.max(b.origin.x);
    let h = (a.origin.y + a.size.height).min(b.origin.y + b.size.height) - a.origin.y.max(b.origin.y);
    w.max(0.0) * h.max(0.0)
}

/// Finder's desktop icons are one window at this level (`kCGDesktopIconWindowLevel`).
const DESKTOP_ICON_LEVEL: isize = -2_147_483_603;
/// The menu bar's window and its status items' (`kCGMainMenuWindowLevel`, `kCGStatusWindowLevel`).
const MENU_BAR_LEVELS: [isize; 2] = [24, 25];
/// The tallest a menu bar is (a notched display's is the tallest, ~38 points).
const MENU_BAR_MAX_HEIGHT: f64 = 60.0;

/// The windows a display capture leaves out: the desktop icons and the menu bar when asked, on
/// the display `bounds` (global points), and Lightair's own when `own`.
fn clutter(content: &SCShareableContent, bounds: CGRect, config: &Config) -> Vec<Retained<SCWindow>> {
    unsafe { content.windows() }
        .iter()
        .filter(|w| unsafe {
            let layer = w.windowLayer();
            let frame = w.frame();
            let owner = w.owningApplication();
            let bundle = owner.as_ref().map(|a| a.bundleIdentifier().to_string());
            let own = config.exclude_own && owner.as_ref().is_some_and(|a| a.processID() == own_pid());
            let icons = config.hide_icons
                && layer == DESKTOP_ICON_LEVEL
                && bundle.as_deref() == Some("com.apple.finder")
                && overlap(frame, bounds) > 0.0;
            let strip = frame.size.height <= MENU_BAR_MAX_HEIGHT
                && frame.origin.y <= bounds.origin.y + 1.0
                && overlap(frame, bounds) > 0.0;
            let menubar = config.hide_menubar && MENU_BAR_LEVELS.contains(&layer) && strip;
            own || icons || menubar
        })
        .collect()
}

/// The content filter for a target.
fn filter(target: &Target, config: &Config) -> Result<Retained<SCContentFilter>, Error> {
    let exclude_own = config.exclude_own;
    match target {
        Target::Display(wanted) | Target::Area(Area { display: wanted, .. }) => {
            let hide = config.hide_icons || config.hide_menubar;
            // (apps with no window on screen too: Lightair's own is left out though it only opens one
            // later, as over a recording begun from the menu bar)
            let content = content(hide || !exclude_own, hide)?;
            let display = find_display(&content, wanted).ok_or_else(|| Error::NotFound(format!("display {wanted}")))?;
            if hide {
                // (windows can't be left out beside an app: Lightair's own go in the same list)
                let windows = clutter(&content, unsafe { display.frame() }, config);
                let windows = NSArray::from_retained_slice(&windows);
                return Ok(unsafe {
                    SCContentFilter::initWithDisplay_excludingWindows(SCContentFilter::alloc(), &display, &windows)
                });
            }
            let own: Vec<Retained<SCRunningApplication>> = if exclude_own {
                unsafe { content.applications() }.iter().filter(|a| unsafe { a.processID() } == own_pid()).collect()
            } else {
                Vec::new()
            };
            if exclude_own && own.is_empty() {
                tracing::warn!("capture: Lightair has no window yet, so none it opens can be left out");
            }
            let own = NSArray::from_retained_slice(&own);
            let none = NSArray::<SCWindow>::new();
            Ok(unsafe {
                SCContentFilter::initWithDisplay_excludingApplications_exceptingWindows(
                    SCContentFilter::alloc(),
                    &display,
                    &own,
                    &none,
                )
            })
        }
        Target::Window(id) => {
            // (every window, not only those on screen: one on another Space is still there)
            let content = content(false, false)?;
            let window = unsafe { content.windows() }
                .iter()
                .find(|w| unsafe { w.windowID() } == *id)
                .ok_or_else(|| Error::NotFound(format!("window {id}")))?;
            Ok(unsafe { SCContentFilter::initWithDesktopIndependentWindow(SCContentFilter::alloc(), &window) })
        }
        Target::App { bundle, display } => {
            let content = content(true, false)?;
            let apps: Vec<Retained<SCRunningApplication>> = unsafe { content.applications() }
                .iter()
                .filter(|a| unsafe { a.bundleIdentifier() }.to_string() == *bundle)
                .collect();
            if apps.is_empty() {
                return Err(Error::NotFound(format!("app {bundle}")));
            }
            let display = match display {
                Some(wanted) => {
                    find_display(&content, wanted).ok_or_else(|| Error::NotFound(format!("display {wanted}")))?
                }
                // the display that shows most of the app's windows
                None => {
                    let pids: Vec<i32> = apps.iter().map(|a| unsafe { a.processID() }).collect();
                    let frames: Vec<CGRect> = unsafe { content.windows() }
                        .iter()
                        .filter(|w| unsafe {
                            w.windowLayer() == 0 && w.owningApplication().is_some_and(|a| pids.contains(&a.processID()))
                        })
                        .map(|w| unsafe { w.frame() })
                        .collect();
                    let shown = |d: &SCDisplay| {
                        let bounds = unsafe { d.frame() };
                        frames.iter().map(|f| overlap(*f, bounds)).sum::<f64>()
                    };
                    unsafe { content.displays() }
                        .iter()
                        .max_by(|a, b| shown(a).total_cmp(&shown(b)))
                        .filter(|d| shown(d) > 0.0)
                        .or_else(|| main_display(&content))
                        .ok_or_else(|| Error::NotFound("a display".into()))?
                }
            };
            let apps = NSArray::from_retained_slice(&apps);
            let none = NSArray::<SCWindow>::new();
            Ok(unsafe {
                SCContentFilter::initWithDisplay_includingApplications_exceptingWindows(
                    SCContentFilter::alloc(),
                    &display,
                    &apps,
                    &none,
                )
            })
        }
    }
}

/// Pixels to a point of what the filter captures.
fn pixels_to_point(filter: &SCContentFilter) -> f64 {
    let scale = unsafe { filter.pointPixelScale() } as f64;
    if scale > 0.0 { scale } else { 1.0 }
}

/// The filter's content at full resolution, in pixels (`crop`: only that part of it, in points).
fn native_size(filter: &SCContentFilter, crop: Option<CGRect>) -> (u32, u32) {
    let size = crop.unwrap_or_else(|| unsafe { filter.contentRect() }).size;
    let scale = pixels_to_point(filter);
    (((size.width * scale).round() as u32).max(2), ((size.height * scale).round() as u32).max(2))
}

/// The display a `Display` target names, as its id (empty: the main display).
fn display_id(wanted: &str) -> Option<u32> {
    if wanted.is_empty() {
        return Some(unsafe { CGMainDisplayID() });
    }
    if let Ok(id) = wanted.parse::<u32>() {
        return Some(id);
    }
    active_ids().into_iter().find(|&id| display_uuid(id).eq_ignore_ascii_case(wanted))
}

/// [`display_id`] of a display that's connected.
fn active_display(wanted: &str) -> Option<u32> {
    display_id(wanted).filter(|id| active_ids().contains(id))
}

/// The height in points of the notch's strip on a display (its safe area's top inset): 0
/// without a notch. AppKit's screens answer from any thread.
pub fn notch(wanted: &str) -> f64 {
    let Some(id) = display_id(wanted) else { return 0.0 };
    let Some(class) = AnyClass::get(c"NSScreen") else { return 0.0 };
    objc2::rc::autoreleasepool(|_| unsafe {
        let screens: Option<Retained<NSArray<AnyObject>>> = msg_send![class, screens];
        let Some(screens) = screens else { return 0.0 };
        let key = super::ns("NSScreenNumber");
        for screen in screens.iter() {
            let description: Retained<NSDictionary<AnyObject, AnyObject>> = msg_send![&*screen, deviceDescription];
            let number = description.objectForKey(&key).and_then(|n| n.downcast::<NSNumber>().ok());
            if number.is_some_and(|n| n.unsignedIntValue() == id) {
                let responds: bool = msg_send![&*screen, respondsToSelector: objc2::sel!(safeAreaInsets)];
                if !responds {
                    return 0.0;
                }
                let insets: objc2_foundation::NSEdgeInsets = msg_send![&*screen, safeAreaInsets];
                return insets.top.max(0.0);
            }
        }
        0.0
    })
}

fn rect(x: f64, y: f64, width: f64, height: f64) -> CGRect {
    CGRect { origin: objc2_core_foundation::CGPoint { x, y }, size: objc2_core_foundation::CGSize { width, height } }
}

/// The part of a display to take, in points: an area, or what's below the notch when that's asked
/// for and the display has one. `None`: all of the target.
fn crop_of(target: &Target, config: &Config, filter: &SCContentFilter) -> Result<Option<CGRect>, Error> {
    let size = unsafe { filter.contentRect() }.size;
    match target {
        Target::Area(area) => {
            let scale = pixels_to_point(filter);
            let bounds = ((size.width * scale).round() as u32, (size.height * scale).round() as u32);
            let (l, t, r, b) = area
                .within(bounds, scale.round() as u32)
                .ok_or_else(|| Error::NotFound(format!("that part of display {}", area.display)))?;
            let points = |v: u32| v as f64 / scale;
            Ok(Some(rect(points(l), points(t), points(r - l), points(b - t))))
        }
        Target::Display(wanted) if config.hide_notch => {
            let strip = notch(wanted);
            Ok((strip > 0.0).then(|| rect(0.0, strip, size.width, (size.height - strip).max(2.0))))
        }
        _ => Ok(None),
    }
}

/// A window's frame on the desktop now, in points; `None` when it's gone.
fn window_frame(id: u32) -> Option<CGRect> {
    use objc2_core_graphics::{CGWindowListCopyWindowInfo, CGWindowListOption, kCGWindowBounds};
    let list = CGWindowListCopyWindowInfo(CGWindowListOption::OptionIncludingWindow, id)?;
    // (a CFArray of CFDictionaries is an NSArray of NSDictionaries, toll-free)
    let list: &NSArray<NSDictionary<AnyObject, AnyObject>> =
        unsafe { &*(CFRetained::as_ptr(&list).as_ptr() as *const _) };
    let info = list.firstObject()?;
    let key: &objc2_foundation::NSString = unsafe { &*(kCGWindowBounds as *const _ as *const _) };
    let bounds = info.objectForKey(key)?;
    let mut r = CGRect::default();
    let dict = Retained::as_ptr(&bounds) as *const c_void;
    unsafe { CGRectMakeWithDictionaryRepresentation(dict, &mut r) }.then_some(r)
}

pub fn refresh_rate(display: &str) -> Option<f64> {
    let id = active_display(display)?;
    unsafe {
        let mode = CGDisplayCopyDisplayMode(id);
        if mode.is_null() {
            return None;
        }
        let rate = CGDisplayModeGetRefreshRate(mode);
        CGDisplayModeRelease(mode);
        Some(rate)
    }
}

pub fn place(target: &Target) -> Option<Rect> {
    let of = |r: CGRect| Rect { x: r.origin.x, y: r.origin.y, width: r.size.width, height: r.size.height };
    match target {
        Target::Display(wanted) => active_display(wanted).map(|id| of(unsafe { CGDisplayBounds(id) })),
        Target::Window(id) => objc2::rc::autoreleasepool(|_| window_frame(*id)).map(of),
        Target::Area(area) => {
            let id = active_display(&area.display)?;
            let bounds = unsafe { CGDisplayBounds(id) };
            let pixels = pixel_size(id, bounds);
            let scale = pixels.0 as f64 / bounds.size.width.max(1.0);
            let (l, t, r, b) = area.within(pixels, scale.round() as u32)?;
            Some(Rect {
                x: bounds.origin.x + l as f64 / scale,
                y: bounds.origin.y + t as f64 / scale,
                width: (r - l) as f64 / scale,
                height: (b - t) as f64 / scale,
            })
        }
        Target::App { .. } => None,
    }
}

fn configuration(config: &Config, size: (u32, u32), crop: Option<CGRect>) -> Retained<SCStreamConfiguration> {
    unsafe {
        let c = SCStreamConfiguration::new();
        // even sizes: 4:2:0 formats need them, and encoders prefer them
        c.setWidth((size.0.max(2) & !1) as usize);
        c.setHeight((size.1.max(2) & !1) as usize);
        c.setMinimumFrameInterval(CMTime {
            value: 1,
            timescale: config.fps.clamp(1, 240) as i32,
            flags: CMTimeFlags::Valid,
            epoch: 0,
        });
        c.setPixelFormat(config.format.fourcc());
        if config.format == crate::PixelFormat::Bgra {
            c.setColorSpaceName(kCGColorSpaceSRGB);
        }
        if config.format == crate::PixelFormat::RgbaF16 {
            // HDR as the display shows it (macOS 15 and later): ScreenCaptureKit's own HDR stream
            // (10-bit 4:4:4 Y'CbCr, PQ in Display P3, tagged so: its 16-bit float output is
            // clipped at SDR white); earlier, 16-bit float in SDR
            let responds: bool = msg_send![&c, respondsToSelector: objc2::sel!(setCaptureDynamicRange:)];
            if responds {
                let preset = SCStreamConfiguration::streamConfigurationWithPreset(
                    objc2_screen_capture_kit::SCStreamConfigurationPreset::CaptureHDRStreamLocalDisplay,
                );
                c.setPixelFormat(preset.pixelFormat());
                c.setCaptureDynamicRange(preset.captureDynamicRange());
                c.setColorSpaceName(kCGColorSpaceDisplayP3_PQ);
            } else {
                c.setColorSpaceName(kCGColorSpaceExtendedLinearSRGB);
            }
        }
        if let Some(crop) = crop {
            c.setSourceRect(crop);
        }
        c.setShowsCursor(config.cursor);
        c.setQueueDepth(config.queue_depth.clamp(3, 8) as isize);
        c.setScalesToFit(true);
        c.setPreservesAspectRatio(true);
        c.setCapturesAudio(false);
        c
    }
}

pub struct Stream {
    stream: Retained<SCStream>,
    output: Retained<Output>,
    _queue: DispatchRetained<DispatchQueue>,
    /// The size asked for (when the config gives none, the target's own when started).
    size: (u32, u32),
    /// The part of a display taken (an area, or what's below its notch), in points.
    crop: Option<CGRect>,
}

// ScreenCaptureKit's streams may be configured and stopped from any thread; the output's state
// is behind locks and atomics.
unsafe impl Send for Stream {}
unsafe impl Sync for Stream {}

/// Waits for a stream call's completion handler: `Ok` or the error's text.
fn completion(what: &str, call: impl FnOnce(&block2::DynBlock<dyn Fn(*mut NSError)>)) -> Result<(), Error> {
    let got = answer(what, |tx| {
        let block = RcBlock::new(move |error: *mut NSError| {
            let _ = tx.send(unsafe { error.as_ref() }.map(|e| (e.code(), error_text(e))));
        });
        call(&block);
    })?;
    match got {
        None => Ok(()),
        Some((code, text)) if code == USER_DECLINED => Err(Error::Permission(format!("screen recording: {text}"))),
        Some((_, text)) => Err(Error::Failed(format!("{what}: {text}"))),
    }
}

impl Stream {
    pub fn start(target: &Target, config: &Config, sink: Box<dyn VideoSink>) -> Result<Stream, Error> {
        let filter = filter(target, config)?;
        let crop = crop_of(target, config, &filter)?;
        let size = config.size.unwrap_or_else(|| native_size(&filter, crop));
        let configuration = configuration(config, size, crop);
        let output = Output::new(sink);
        let stream = unsafe {
            SCStream::initWithFilter_configuration_delegate(
                SCStream::alloc(),
                &filter,
                &configuration,
                Some(ProtocolObject::from_ref(&*output)),
            )
        };
        if let Some(clock) = unsafe { stream.synchronizationClock() } {
            let _ = output.ivars().clock.set(Clock(clock));
        }
        let queue = DispatchQueue::new("app.lightair.capture.screen", None);
        unsafe {
            stream.addStreamOutput_type_sampleHandlerQueue_error(
                ProtocolObject::from_ref(&*output),
                SCStreamOutputType::Screen,
                Some(&queue),
            )
        }
        .map_err(|e| Error::Failed(format!("the stream's output: {}", error_text(&e))))?;
        completion("starting the capture", |done| unsafe { stream.startCaptureWithCompletionHandler(Some(done)) })?;
        Ok(Stream { stream, output, _queue: queue, size, crop })
    }

    pub fn reconfigure(&self, config: &Config) -> Result<(), Error> {
        let configuration = configuration(config, config.size.unwrap_or(self.size), self.crop);
        completion("changing the capture", |done| unsafe {
            self.stream.updateConfiguration_completionHandler(&configuration, Some(done))
        })
    }

    pub fn size(&self) -> (u32, u32) {
        match self.output.ivars().size.load(Ordering::Relaxed) {
            0 => self.size,
            packed => ((packed >> 32) as u32, packed as u32),
        }
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        self.output.ivars().alive.store(false, Ordering::Release);
        // stopping finishes on ScreenCaptureKit's own time; the stream and its output are kept
        // until it has
        let keep = (self.stream.clone(), self.output.clone());
        let done = RcBlock::new(move |_: *mut NSError| {
            let _ = &keep;
        });
        unsafe { self.stream.stopCaptureWithCompletionHandler(Some(&done)) };
    }
}
