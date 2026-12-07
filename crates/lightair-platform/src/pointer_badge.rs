//! A small badge by the real pointer, on the user's screen only, while what viewers see is
//! zoomed in (the live follow-zoom, `lightair_engine::pointer::live_zoom`): a static magnifier in
//! a small dark circle with a white edge, close by the arrow, nothing that changes with the zoom
//! so it doesn't draw the eye. Clicks go through it, it never takes focus, and it's on every
//! Space.
//!
//! Kept out of the picture: the window is marked not to be shared (NSWindowSharingNone), and
//! ScreenCaptureKit leaves it out of display streams, OBS's screen capture's included, even
//! when that shows Lightair's own windows (checked on macOS 27: a stream with OBS's filter, a
//! not-shared window over a window of ours; the shared control showed it). Other platforms: none
//! yet.
//!
//! Main thread only.

/// The badge (hidden until shown).
pub struct Badge {
    imp: imp::Badge,
}

impl Badge {
    /// `None` where there's no badge (not macOS).
    pub fn new() -> Option<Badge> {
        imp::Badge::new().map(|imp| Badge { imp })
    }

    /// Shows it by the pointer (following it while shown), or hides it.
    pub fn show(&mut self, shown: bool) {
        self.imp.show(shown)
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use objc2::encode::{Encode, Encoding, RefEncode};
    use objc2::msg_send;
    use objc2::rc::{Allocated, Retained};
    use objc2::runtime::{AnyClass, AnyObject, Bool};
    use objc2_foundation::NSString;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct Point {
        x: f64,
        y: f64,
    }
    unsafe impl Encode for Point {
        const ENCODING: Encoding = Encoding::Struct("CGPoint", &[f64::ENCODING, f64::ENCODING]);
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct Size {
        w: f64,
        h: f64,
    }
    unsafe impl Encode for Size {
        const ENCODING: Encoding = Encoding::Struct("CGSize", &[f64::ENCODING, f64::ENCODING]);
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct Rect {
        origin: Point,
        size: Size,
    }
    unsafe impl Encode for Rect {
        const ENCODING: Encoding = Encoding::Struct("CGRect", &[Point::ENCODING, Size::ENCODING]);
    }

    /// A CGColorRef (opaque).
    #[repr(C)]
    struct CgColor {
        _private: [u8; 0],
    }
    unsafe impl RefEncode for CgColor {
        const ENCODING_REF: Encoding = Encoding::Pointer(&Encoding::Struct("CGColor", &[]));
    }

    // NSPanel, NSImageView
    #[link(name = "AppKit", kind = "framework")]
    unsafe extern "C" {}

    /// Its size (points, a circle), and where it sits from the pointer's tip (below right of the
    /// arrow).
    const W: f64 = 16.0;
    const H: f64 = 16.0;
    const OFFSET: (f64, f64) = (11.0, 13.0);

    pub struct Badge {
        panel: Retained<AnyObject>,
        shown: bool,
    }

    fn rect(x: f64, y: f64, w: f64, h: f64) -> Rect {
        Rect { origin: Point { x, y }, size: Size { w, h } }
    }

    fn color(r: f64, g: f64, b: f64, a: f64) -> Option<Retained<AnyObject>> {
        let class = AnyClass::get(c"NSColor")?;
        unsafe { msg_send![class, colorWithSRGBRed: r, green: g, blue: b, alpha: a] }
    }

    impl Badge {
        pub fn new() -> Option<Badge> {
            unsafe {
                let panel_class = AnyClass::get(c"NSPanel")?;
                let panel: Allocated<AnyObject> = msg_send![panel_class, alloc];
                // borderless (0) | non-activating panel (1 << 7); buffered (2)
                let panel: Retained<AnyObject> = msg_send![panel, initWithContentRect: rect(0.0, 0.0, W, H), styleMask: 1usize << 7, backing: 2usize, defer: Bool::NO];
                let clear: Retained<AnyObject> = msg_send![AnyClass::get(c"NSColor")?, clearColor];
                let _: () = msg_send![&*panel, setOpaque: Bool::NO];
                let _: () = msg_send![&*panel, setBackgroundColor: &*clear];
                let _: () = msg_send![&*panel, setHasShadow: Bool::YES];
                let _: () = msg_send![&*panel, setIgnoresMouseEvents: Bool::YES];
                let _: () = msg_send![&*panel, setHidesOnDeactivate: Bool::NO];
                let _: () = msg_send![&*panel, setReleasedWhenClosed: Bool::NO];
                // above everything, the menu bar and full-screen apps included (screen saver level)
                let _: () = msg_send![&*panel, setLevel: 1000isize];
                // every Space, stays put, not in the window cycle, beside full-screen apps
                let _: () = msg_send![&*panel, setCollectionBehavior: (1usize | 1 << 4 | 1 << 6 | 1 << 8)];
                // NSWindowSharingNone: never in a screen capture
                let _: () = msg_send![&*panel, setSharingType: 0usize];

                // a dark circle
                let content: Retained<AnyObject> = msg_send![&*panel, contentView];
                let _: () = msg_send![&*content, setWantsLayer: Bool::YES];
                let layer: Option<Retained<AnyObject>> = msg_send![&*content, layer];
                if let (Some(layer), Some(fill), Some(edge)) =
                    (layer, color(0.08, 0.08, 0.09, 0.86), color(1.0, 1.0, 1.0, 1.0))
                {
                    let fill: *mut CgColor = msg_send![&*fill, CGColor];
                    let edge: *mut CgColor = msg_send![&*edge, CGColor];
                    let _: () = msg_send![&*layer, setBackgroundColor: fill];
                    let _: () = msg_send![&*layer, setBorderColor: edge];
                    let _: () = msg_send![&*layer, setBorderWidth: 1.25f64];
                    let _: () = msg_send![&*layer, setCornerRadius: H / 2.0];
                }
                let white = color(1.0, 1.0, 1.0, 1.0)?;
                // the magnifier (SF Symbols)
                if let Some(image_class) = AnyClass::get(c"NSImage") {
                    let name = NSString::from_str("plus.magnifyingglass");
                    let nil: *mut AnyObject = std::ptr::null_mut();
                    let image: Option<Retained<AnyObject>> =
                        msg_send![image_class, imageWithSystemSymbolName: &*name, accessibilityDescription: nil];
                    if let (Some(image), Some(view_class)) = (image, AnyClass::get(c"NSImageView")) {
                        let view: Retained<AnyObject> = msg_send![view_class, imageViewWithImage: &*image];
                        let _: () = msg_send![&*view, setFrame: rect((W - 10.0) / 2.0, (H - 10.0) / 2.0, 10.0, 10.0)];
                        let _: () = msg_send![&*view, setContentTintColor: &*white];
                        let _: () = msg_send![&*content, addSubview: &*view];
                    }
                }
                Some(Badge { panel, shown: false })
            }
        }

        pub fn show(&mut self, shown: bool) {
            if !shown {
                if self.shown {
                    self.shown = false;
                    let _: () = unsafe { msg_send![&*self.panel, orderOut: std::ptr::null_mut::<AnyObject>()] };
                }
                return;
            }
            // global points (top-left origin) → AppKit's (bottom-left of the main display)
            let (px, py) = crate::input::pointer();
            let (_, _, _, main_h) = crate::input::main_display();
            let origin = Point { x: px as f64 + OFFSET.0, y: main_h as f64 - (py as f64 + OFFSET.1 + H) };
            unsafe {
                let _: () = msg_send![&*self.panel, setFrameOrigin: origin];
                if !self.shown {
                    let _: () = msg_send![&*self.panel, orderFrontRegardless];
                }
            }
            self.shown = true;
        }
    }

    impl Drop for Badge {
        fn drop(&mut self) {
            let _: () = unsafe { msg_send![&*self.panel, close] };
        }
    }
}

#[cfg(not(target_os = "macos"))]
mod imp {
    pub struct Badge;

    impl Badge {
        pub fn new() -> Option<Badge> {
            None
        }

        pub fn show(&mut self, _: bool) {}
    }
}
