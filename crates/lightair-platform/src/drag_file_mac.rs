//! Dragging a file out through an AppKit dragging session.

use std::cell::{Cell, RefCell};
use std::path::Path;

use objc2::rc::{Retained, Weak};
use objc2::runtime::{NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{AnyThread, DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send};
use objc2_app_kit::{
    NSApplication, NSBitmapFormat, NSBitmapImageRep, NSDeviceRGBColorSpace, NSDragOperation, NSDraggingContext,
    NSDraggingItem, NSDraggingSession, NSDraggingSource, NSEvent, NSEventModifierFlags, NSEventType, NSImage, NSView,
    NSWorkspace,
};
use objc2_foundation::{NSArray, NSPoint, NSProcessInfo, NSRect, NSSize, NSString, NSURL};

use super::{Done, Ended, Picture, dropped};
use crate::overlay::from_appkit;
use crate::status_item::guarded;

struct Ivars {
    done: Cell<Option<Done>>,
    view: Weak<NSView>,
}

define_class!(
    // SAFETY: NSObject has no rules for subclasses, and there's no Drop.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "LightairFileDragSource"]
    #[ivars = Ivars]
    struct Source;

    unsafe impl NSObjectProtocol for Source {}

    unsafe impl NSDraggingSource for Source {
        #[unsafe(method(draggingSession:sourceOperationMaskForDraggingContext:))]
        fn allowed(&self, _: &NSDraggingSession, _: NSDraggingContext) -> NSDragOperation {
            // (a move would take the recording out of its folder)
            NSDragOperation::Copy
        }

        #[unsafe(method(draggingSession:endedAtPoint:operation:))]
        fn ended(&self, _: &NSDraggingSession, point: NSPoint, operation: NSDragOperation) {
            guarded(|| self.finish(point, operation));
        }

        #[unsafe(method(ignoreModifierKeysForDraggingSession:))]
        fn ignore_modifiers(&self, _: &NSDraggingSession) -> bool {
            true
        }
    }
);

thread_local! {
    /// The drag that's on.
    static NOW: RefCell<Option<Retained<Source>>> = const { RefCell::new(None) };
}

impl Source {
    fn finish(&self, point: NSPoint, operation: NSDragOperation) {
        // (held until the end of this call)
        let _this = NOW.take();
        if let Some(view) = self.ivars().view.load() {
            release(&view);
        }
        let Some(done) = self.ivars().done.take() else { return };
        let at = from_appkit(self.mtm(), NSRect::new(point, NSSize::new(0.0, 0.0)));
        done(if operation == NSDragOperation::None { Ended::Cancelled } else { dropped(at.x, at.y) });
    }
}

/// A mouse event at a point of the view's window.
fn mouse(view: &NSView, kind: NSEventType, at: NSPoint) -> Option<Retained<NSEvent>> {
    let window = view.window()?;
    NSEvent::mouseEventWithType_location_modifierFlags_timestamp_windowNumber_context_eventNumber_clickCount_pressure(
        kind,
        at,
        NSEventModifierFlags::empty(),
        NSProcessInfo::processInfo().systemUptime(),
        window.windowNumber(),
        None,
        0,
        1,
        if kind == NSEventType::LeftMouseUp { 0.0 } else { 1.0 },
    )
}

/// Tells the view the button is up, far outside it.
fn release(view: &NSView) {
    if let Some(up) = mouse(view, NSEventType::LeftMouseUp, NSPoint::new(-32000.0, -32000.0)) {
        view.mouseUp(&up);
    }
}

fn image(picture: &Picture) -> Option<Retained<NSImage>> {
    let (w, h) = (picture.width as isize, picture.height as isize);
    let rep = unsafe {
        NSBitmapImageRep::initWithBitmapDataPlanes_pixelsWide_pixelsHigh_bitsPerSample_samplesPerPixel_hasAlpha_isPlanar_colorSpaceName_bitmapFormat_bytesPerRow_bitsPerPixel(
            NSBitmapImageRep::alloc(), std::ptr::null_mut(), w, h, 8, 4, true, false, NSDeviceRGBColorSpace,
            NSBitmapFormat::AlphaNonpremultiplied, w * 4, 32,
        )
    }?;
    let data = rep.bitmapData();
    if data.is_null() {
        return None;
    }
    unsafe { std::ptr::copy_nonoverlapping(picture.rgba.as_ptr(), data, picture.rgba.len()) };
    let size = NSSize::new(picture.width as f64 / picture.scale, picture.height as f64 / picture.scale);
    rep.setSize(size);
    let image = NSImage::initWithSize(NSImage::alloc(), size);
    image.addRepresentation(&rep);
    Some(image)
}

pub fn start(window: &crate::overlay::NativeHandle, path: &Path, picture: Option<Picture>, done: Done) -> bool {
    let Some(mtm) = MainThreadMarker::new() else { return false };
    let (Some(view), Some(text)) = (window.view(), path.to_str()) else { return false };
    let Some(own) = view.window() else { return false };
    if NOW.with_borrow(Option::is_some) || NSEvent::pressedMouseButtons() & 1 == 0 {
        return false;
    }
    let here = own.mouseLocationOutsideOfEventStream();
    // the press or move we're called from, or one like it when we're called a little later
    let event = NSApplication::sharedApplication(mtm)
        .currentEvent()
        .filter(|e| matches!(e.r#type(), NSEventType::LeftMouseDown | NSEventType::LeftMouseDragged))
        .filter(|e| e.windowNumber() == own.windowNumber());
    let (event, at) = match event {
        Some(event) => {
            let at = event.locationInWindow();
            (event, at)
        }
        None => match mouse(&view, NSEventType::LeftMouseDragged, here) {
            Some(event) => (event, here),
            None => return false,
        },
    };

    let path = NSString::from_str(text);
    let (image, grab) = match picture.as_ref().and_then(|p| Some((image(p)?, p.grab))) {
        Some(found) => found,
        // the file's own icon, held by its middle
        None => {
            let icon = NSWorkspace::sharedWorkspace().iconForFile(&path);
            icon.setSize(NSSize::new(64.0, 64.0));
            (icon, (32.0, 32.0))
        }
    };
    let size = image.size();
    let at = view.convertPoint_fromView(at, None);
    let y = if view.isFlipped() { at.y - grab.1 } else { at.y - size.height + grab.1 };
    let frame = NSRect::new(NSPoint::new(at.x - grab.0, y), size);

    let url = NSURL::fileURLWithPath(&path);
    let item = NSDraggingItem::initWithPasteboardWriter(NSDraggingItem::alloc(), ProtocolObject::from_ref(&*url));
    unsafe { item.setDraggingFrame_contents(frame, Some(&image)) };

    let ivars = Ivars { done: Cell::new(Some(done)), view: Weak::from_retained(&view) };
    let source = mtm.alloc::<Source>().set_ivars(ivars);
    let source: Retained<Source> = unsafe { msg_send![super(source), init] };
    NOW.set(Some(source.clone()));
    let session = view.beginDraggingSessionWithItems_event_source(
        &NSArray::from_retained_slice(&[item]),
        &event,
        ProtocolObject::from_ref(&*source),
    );
    session.setAnimatesToStartingPositionsOnCancelOrFail(true);
    true
}
