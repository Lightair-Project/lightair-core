//! The icon in the menu bar: an `NSStatusItem` with pictures drawn from shapes.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, Bool, NSObject, NSObjectProtocol};
use objc2::{AnyThread, DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::{
    NSAccessibility, NSAppearance, NSAppearanceNameAqua, NSAppearanceNameDarkAqua, NSApplication, NSBezierPath,
    NSBitmapImageRep, NSColor, NSCompositingOperation, NSControlStateValueOn, NSDeviceRGBColorSpace, NSEventMask,
    NSEventModifierFlags, NSEventType, NSFont, NSFontAttributeName, NSForegroundColorAttributeName, NSGraphicsContext,
    NSImage, NSImageCacheMode, NSMenu, NSMenuItem, NSStatusBar, NSStatusItem, NSStringDrawing,
    NSVariableStatusItemLength, NSWindowOcclusionState,
};
use objc2_foundation::{NSArray, NSAttributedStringKey, NSDictionary, NSPoint, NSRect, NSSize, NSString};

use super::{Event, Item, Look, Mark, Row, State, guarded, time_text};
use crate::overlay::Frame;

type Handler = Rc<dyn Fn(Event)>;

struct Ivars {
    handler: Handler,
    rows: RefCell<Vec<Row>>,
    item: RefCell<Option<Retained<NSStatusItem>>>,
}

define_class!(
    // SAFETY: NSObject has no rules for subclasses, and there's no Drop.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "LightairStatusItemTarget"]
    #[ivars = Ivars]
    struct Target;

    unsafe impl NSObjectProtocol for Target {}

    impl Target {
        #[unsafe(method(clicked:))]
        fn clicked(&self, _: Option<&AnyObject>) {
            guarded(|| self.on_click());
        }

        #[unsafe(method(picked:))]
        fn picked(&self, sender: &NSMenuItem) {
            let handler = self.ivars().handler.clone();
            let id = sender.tag() as u32;
            guarded(|| handler(Event::Picked(id)));
        }
    }
);

impl Target {
    fn on_click(&self) {
        let mtm = self.mtm();
        // (pressed by a screen reader there's no mouse event: a plain click)
        let right = NSApplication::sharedApplication(mtm).currentEvent().is_some_and(|e| match e.r#type() {
            NSEventType::RightMouseDown | NSEventType::RightMouseUp => true,
            NSEventType::LeftMouseDown | NSEventType::LeftMouseUp => {
                e.modifierFlags().contains(NSEventModifierFlags::Control)
            }
            _ => false,
        });
        let Some(item) = self.ivars().item.borrow().clone() else { return };
        let handler = self.ivars().handler.clone();
        let at = frame(mtm, &item).unwrap_or_default();
        if !right {
            handler(Event::Click { at });
            return;
        }
        handler(Event::RightClick { at });
        // (the handler may have removed the icon, or changed the menu)
        let rows = self.ivars().rows.borrow().clone();
        if rows.is_empty() || self.ivars().item.borrow().is_none() {
            return;
        }
        let menu = self.menu(&rows);
        // With a menu set, a press opens it at the icon and returns once it has closed; without one again,
        // the next click is ours.
        item.setMenu(Some(&menu));
        if let Some(button) = item.button(mtm) {
            unsafe { button.performClick(None) };
        }
        item.setMenu(None);
    }

    fn menu(&self, rows: &[Row]) -> Retained<NSMenu> {
        let mtm = self.mtm();
        let menu = NSMenu::new(mtm);
        menu.setAutoenablesItems(false);
        for row in rows {
            let Row::Item(item) = row else {
                menu.addItem(&NSMenuItem::separatorItem(mtm));
                continue;
            };
            menu.addItem(&self.menu_item(item));
        }
        menu
    }

    fn menu_item(&self, item: &Item) -> Retained<NSMenuItem> {
        let key = key_equivalent(&item.shortcut);
        let title = match &key {
            // (a shortcut AppKit has no sign for)
            None if !item.shortcut.is_empty() => format!("{}  {}", item.title, item.shortcut),
            _ => item.title.clone(),
        };
        let (key, modifiers) = key.unwrap_or((String::new(), NSEventModifierFlags::empty()));
        let row = NSMenuItem::new(self.mtm());
        row.setTitle(&NSString::from_str(&title));
        row.setKeyEquivalent(&NSString::from_str(&key));
        row.setKeyEquivalentModifierMask(modifiers);
        row.setTag(item.id as isize);
        row.setEnabled(item.enabled);
        if item.checked {
            row.setState(NSControlStateValueOn);
        }
        unsafe {
            row.setTarget(Some(self));
            row.setAction(Some(sel!(picked:)));
        }
        row
    }
}

/// "⌃⌘R" as AppKit's key and modifiers.
fn key_equivalent(shortcut: &str) -> Option<(String, NSEventModifierFlags)> {
    let mut modifiers = NSEventModifierFlags::empty();
    let mut rest = shortcut.trim();
    while let Some(c) = rest.chars().next() {
        modifiers |= match c {
            '⌃' => NSEventModifierFlags::Control,
            '⌥' => NSEventModifierFlags::Option,
            '⇧' => NSEventModifierFlags::Shift,
            '⌘' => NSEventModifierFlags::Command,
            _ => break,
        };
        rest = &rest[c.len_utf8()..];
    }
    let mut chars = rest.chars();
    let key = match (chars.next()?, chars.next()) {
        ('↩', None) => '\r',
        ('⎋', None) => '\u{1b}',
        ('⇥', None) => '\t',
        ('⌫', None) => '\u{8}',
        ('␣', None) => ' ',
        ('↑', None) => '\u{F700}',
        ('↓', None) => '\u{F701}',
        ('←', None) => '\u{F702}',
        ('→', None) => '\u{F703}',
        (c, None) => c.to_lowercase().next()?,
        // F1 to F24
        ('F', Some(_)) => {
            let n: u32 = rest[1..].parse().ok().filter(|n| (1..=24).contains(n))?;
            char::from_u32(0xF703 + n)?
        }
        _ => return None,
    };
    Some((key.to_string(), modifiers))
}

pub struct StatusItem {
    item: Retained<NSStatusItem>,
    target: Retained<Target>,
    look: Cell<Option<Look>>,
    mtm: MainThreadMarker,
}

impl StatusItem {
    pub fn new(handler: Handler) -> Option<StatusItem> {
        let mtm = MainThreadMarker::new()?;
        let item = NSStatusBar::systemStatusBar().statusItemWithLength(NSVariableStatusItemLength);
        let button = item.button(mtm)?;
        // (its place among the other icons is remembered by this name)
        item.setAutosaveName(Some(&NSString::from_str("LightairIcon")));
        let ivars = Ivars { handler, rows: RefCell::default(), item: RefCell::new(Some(item.clone())) };
        let target = mtm.alloc::<Target>().set_ivars(ivars);
        let target: Retained<Target> = unsafe { msg_send![super(target), init] };
        unsafe {
            button.setTarget(Some(&target));
            button.setAction(Some(sel!(clicked:)));
        }
        button.sendActionOn(NSEventMask::LeftMouseUp | NSEventMask::RightMouseUp);
        let this = StatusItem { item, target, look: Cell::new(None), mtm };
        this.set(Look { state: State::Ready, live: false });
        this.set_tip("Lightair");
        Some(this)
    }

    pub fn set(&self, look: Look) {
        if self.look.replace(Some(look)) == Some(look) {
            return;
        }
        if let Some(button) = self.item.button(self.mtm) {
            button.setImage(Some(&image(look)));
        }
    }

    pub fn set_tip(&self, tip: &str) {
        if let Some(button) = self.item.button(self.mtm) {
            let tip = NSString::from_str(tip);
            button.setToolTip(Some(&tip));
            button.setAccessibilityLabel(Some(&tip));
        }
    }

    pub fn set_menu(&self, rows: Vec<Row>) {
        *self.target.ivars().rows.borrow_mut() = rows;
    }

    pub fn place(&self) -> Option<Frame> {
        self.shows_time().then(|| frame(self.mtm, &self.item)).flatten()
    }

    pub fn shows_time(&self) -> bool {
        let window = self.item.button(self.mtm).and_then(|b| b.window());
        let Some(window) = window.filter(|_| self.item.isVisible()) else { return false };
        if !window.occlusionState().contains(NSWindowOcclusionState::Visible) {
            return false;
        }
        let Some(screen) = window.screen() else { return false };
        let at = crate::overlay::from_appkit(self.mtm, window.frame());
        let bounds = crate::overlay::from_appkit(self.mtm, screen.frame());
        let inside = at.x >= bounds.x && at.x + at.w <= bounds.x + bounds.w;
        inside && !crate::overlay::notch(self.mtm, &screen).is_some_and(|n| n.overlaps(&at))
    }
}

impl Drop for StatusItem {
    fn drop(&mut self) {
        self.target.ivars().item.take();
        if let Some(button) = self.item.button(self.mtm) {
            unsafe { button.setTarget(None) };
        }
        NSStatusBar::systemStatusBar().removeStatusItem(&self.item);
    }
}

/// Where the icon's window is.
fn frame(mtm: MainThreadMarker, item: &NSStatusItem) -> Option<Frame> {
    let window = item.button(mtm)?.window()?;
    Some(crate::overlay::from_appkit(mtm, window.frame()))
}

/// The mark's height, the pill's, what's either side in the pill, and the space between the mark and
/// the pill, in points.
const MARK: f64 = 13.0;
const PILL: f64 = 18.0;
const PAD: f64 = 8.0;
const GAP: f64 = 13.0;

/// The pill's text, and what's before it: a stop square, pause bars, or nothing.
#[derive(Clone, Copy, PartialEq)]
enum Sign {
    None,
    Stop,
    Pause,
}

fn red() -> Retained<NSColor> {
    // (dark enough for small white text: 5.2 to 1)
    NSColor::colorWithSRGBRed_green_blue_alpha(211.0 / 255.0, 32.0 / 255.0, 46.0 / 255.0, 1.0)
}

fn on_air() -> Retained<NSColor> {
    NSColor::colorWithSRGBRed_green_blue_alpha(1.0, 59.0 / 255.0, 74.0 / 255.0, 1.0)
}

fn round(x: f64, y: f64, w: f64, h: f64, r: f64) -> Retained<NSBezierPath> {
    let rect = NSRect::new(NSPoint::new(x, y), NSSize::new(w, h));
    NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(rect, r, r)
}

/// The text's look: digits all one width, so the pill keeps its size from second to second.
fn attributes(colour: &NSColor) -> Retained<NSDictionary<NSAttributedStringKey, AnyObject>> {
    let font = NSFont::monospacedDigitSystemFontOfSize_weight(12.0, 0.3);
    let keys: [&NSAttributedStringKey; 2] = unsafe { [NSFontAttributeName, NSForegroundColorAttributeName] };
    let values: [&AnyObject; 2] = [&font, colour];
    NSDictionary::from_slices(&keys, &values)
}

/// Draws the mark, its bottom left at a point (y up).
fn draw_mark(x: f64, y: f64, ink: &NSColor, dot: &NSColor) {
    let mark = Mark::new(MARK);
    ink.setFill();
    round(x, y, mark.bar, mark.height, mark.bar / 2.0).fill();
    round(x, y, mark.foot, mark.bar, mark.bar / 2.0).fill();
    dot.setFill();
    let (cx, cy, r) = mark.dot;
    round(x + cx - r, y + mark.height - cy - r, 2.0 * r, 2.0 * r, r).fill();
}

/// The icon's picture. Without red it's a template, which the menu bar colours itself.
fn image(look: Look) -> Retained<NSImage> {
    let (text, sign, filled) = match look.state {
        State::Ready => (None, Sign::None, false),
        State::Countdown(n) => (Some(n.to_string()), Sign::None, true),
        State::Recording(t) => (Some(time_text(t)), Sign::Stop, true),
        State::Paused(t) => (Some(time_text(t)), Sign::Pause, false),
    };
    let text = text.map(|t| NSString::from_str(&t));
    let mark = text.is_none() || look.live;
    let template = !look.live && !filled;

    let words =
        text.as_ref().map_or(0.0, |t| unsafe { t.sizeWithAttributes(Some(&attributes(&NSColor::blackColor()))) }.width);
    let before = if sign == Sign::None { 0.0 } else { 14.0 };
    let pill = text.as_ref().map(|_| (words.ceil() + before + 2.0 * PAD).max(PILL));
    let mark_width = if mark { Mark::new(MARK).width().ceil() } else { 0.0 };
    let pill_x = if mark { mark_width + GAP } else { 0.0 };
    let width = pill.map_or(mark_width, |w| pill_x + w);

    let draw = move |_: NSRect| {
        let done = guarded(|| {
            // white on a dark menu bar, black on a light one, as the menu bar itself does with templates
            let ink = if template { NSColor::blackColor() } else { menu_bar_ink() };
            if mark {
                let dot = if look.live { on_air() } else { ink.clone() };
                draw_mark(0.0, ((PILL - MARK) / 2.0).floor(), &ink, &dot);
            }
            let (Some(text), Some(pill)) = (&text, pill) else { return };
            let words = if filled {
                red().setFill();
                round(pill_x, 0.0, pill, PILL, PILL / 2.0).fill();
                NSColor::whiteColor()
            } else {
                ink.setStroke();
                let edge = round(pill_x + 0.75, 0.75, pill - 1.5, PILL - 1.5, PILL / 2.0 - 0.75);
                edge.setLineWidth(1.5);
                edge.stroke();
                ink
            };
            words.setFill();
            let x = pill_x + PAD;
            match sign {
                Sign::None => {}
                Sign::Stop => round(x, 5.0, 8.0, 8.0, 2.0).fill(),
                Sign::Pause => {
                    round(x, 4.5, 3.0, 9.0, 1.0).fill();
                    round(x + 5.0, 4.5, 3.0, 9.0, 1.0).fill();
                }
            }
            let look = attributes(&words);
            let font = NSFont::monospacedDigitSystemFontOfSize_weight(12.0, 0.3);
            // the digits' middle on the pill's
            let y = (PILL - font.capHeight()) / 2.0 + font.descender();
            // (a lone number sits in the middle of its pill)
            let wide = unsafe { text.sizeWithAttributes(Some(&look)) }.width;
            let x = if sign == Sign::None { pill_x + (pill - wide) / 2.0 } else { x + before };
            unsafe { text.drawAtPoint_withAttributes(NSPoint::new(x, y), Some(&look)) };
        });
        Bool::new(done.is_some())
    };
    let block = RcBlock::new(draw);
    let image = NSImage::imageWithSize_flipped_drawingHandler(NSSize::new(width, PILL), false, &block);
    // (drawn again when the menu bar turns light or dark, or it's on a display of another scale)
    image.setCacheMode(NSImageCacheMode::Never);
    image.setTemplate(template);
    image
}

/// The colour of the menu bar's own icons where we're drawing.
fn menu_bar_ink() -> Retained<NSColor> {
    let dark = is_dark(&NSAppearance::currentDrawingAppearance());
    if dark { NSColor::whiteColor() } else { NSColor::blackColor() }
}

fn is_dark(appearance: &NSAppearance) -> bool {
    let (light, dark) = unsafe { (NSAppearanceNameAqua, NSAppearanceNameDarkAqua) };
    let best = appearance.bestMatchFromAppearancesWithNames(&NSArray::from_slice(&[light, dark]));
    best.is_some_and(|b| &*b == dark)
}

/// The icon drawn into pixels: straight RGBA.
pub fn picture(look: Look, dark: bool, scale: f64) -> Option<(usize, usize, Vec<u8>)> {
    let image = image(look);
    let size = image.size();
    let (w, h) = ((size.width * scale).ceil() as isize, (size.height * scale).ceil() as isize);
    let name = unsafe { if dark { NSAppearanceNameDarkAqua } else { NSAppearanceNameAqua } };
    let appearance = NSAppearance::appearanceNamed(name)?;
    let rep = unsafe {
        NSBitmapImageRep::initWithBitmapDataPlanes_pixelsWide_pixelsHigh_bitsPerSample_samplesPerPixel_hasAlpha_isPlanar_colorSpaceName_bytesPerRow_bitsPerPixel(
            NSBitmapImageRep::alloc(), std::ptr::null_mut(), w, h, 8, 4, true, false, NSDeviceRGBColorSpace, w * 4, 32,
        )
    }?;
    rep.setSize(size);
    let context = NSGraphicsContext::graphicsContextWithBitmapImageRep(&rep)?;
    let all = NSRect::new(NSPoint::new(0.0, 0.0), size);
    let draw = RcBlock::new(|| {
        NSGraphicsContext::saveGraphicsState_class();
        NSGraphicsContext::setCurrentContext(Some(&context));
        image.drawInRect(all);
        if image.isTemplate() {
            if dark { NSColor::whiteColor() } else { NSColor::blackColor() }.setFill();
            objc2_app_kit::NSRectFillUsingOperation(all, NSCompositingOperation::SourceIn);
        }
        NSGraphicsContext::restoreGraphicsState_class();
    });
    appearance.performAsCurrentDrawingAppearance(&draw);
    let data = rep.bitmapData();
    if data.is_null() {
        return None;
    }
    let mut out = unsafe { std::slice::from_raw_parts(data, (w * h * 4) as usize) }.to_vec();
    // (AppKit's pixels are premultiplied)
    for [r, g, b, a] in out.as_chunks_mut::<4>().0 {
        for c in [r, g, b] {
            *c = (*c as u32 * 255).checked_div(*a as u32).unwrap_or(0).min(255) as u8;
        }
    }
    Some((w as usize, h as usize, out))
}
