//! What the examples share: a plain window of their own, an event loop for a while, and pictures
//! written to files.

#![allow(dead_code)]

use std::io::Write;
use std::path::Path;
use std::time::{Duration, Instant};

use lightair_platform::overlay::{Frame, Handle};

/// Writes straight RGBA over a plain background as a BMP.
pub fn write_bmp(path: &Path, w: usize, h: usize, rgba: &[u8], back: [u8; 3]) -> std::io::Result<()> {
    let row = (w * 3).div_ceil(4) * 4;
    let mut out = Vec::with_capacity(54 + row * h);
    out.extend(b"BM");
    out.extend(((54 + row * h) as u32).to_le_bytes());
    out.extend([0; 4]);
    out.extend(54u32.to_le_bytes());
    out.extend(40u32.to_le_bytes());
    out.extend((w as i32).to_le_bytes());
    out.extend((-(h as i32)).to_le_bytes());
    out.extend(1u16.to_le_bytes());
    out.extend(24u16.to_le_bytes());
    out.extend([0; 24]);
    for line in rgba.chunks_exact(w * 4) {
        let start = out.len();
        for p in line.as_chunks::<4>().0 {
            let mix = |k: usize| ((p[k] as u32 * p[3] as u32 + back[k] as u32 * (255 - p[3] as u32)) / 255) as u8;
            out.extend([mix(2), mix(1), mix(0)]);
        }
        out.resize(start + row, 0);
    }
    std::fs::File::create(path)?.write_all(&out)
}

/// Handles this program's events for a while, calling `every` between them, until it says no.
pub fn run(time: Duration, mut every: impl FnMut() -> bool) {
    let end = Instant::now() + time;
    while Instant::now() < end {
        pump();
        if !every() {
            break;
        }
    }
}

pub use native::*;

#[cfg(target_os = "macos")]
mod native {
    use super::*;
    use objc2::rc::{Retained, autoreleasepool};
    use objc2::{MainThreadMarker, MainThreadOnly};
    use objc2_app_kit::{
        NSApplication, NSApplicationActivationPolicy, NSBackingStoreType, NSColor, NSEventMask, NSPanel,
        NSWindowStyleMask,
    };
    use objc2_foundation::{NSDate, NSDefaultRunLoopMode, NSPoint, NSRect, NSSize};

    /// Makes this an app with windows, but none in the Dock.
    pub fn begin() {
        let app = NSApplication::sharedApplication(MainThreadMarker::new().unwrap());
        app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
        app.finishLaunching();
    }

    pub fn pump() {
        autoreleasepool(|_| {
            let app = NSApplication::sharedApplication(MainThreadMarker::new().unwrap());
            let until = NSDate::dateWithTimeIntervalSinceNow(0.01);
            let mode = unsafe { NSDefaultRunLoopMode };
            if let Some(event) =
                app.nextEventMatchingMask_untilDate_inMode_dequeue(NSEventMask::Any, Some(&until), mode, true)
            {
                app.sendEvent(&event);
            }
        });
    }

    /// A window filled with one colour, not shown yet, made as the app's toolkit makes a pop-up: a
    /// titled panel that doesn't show its title bar.
    pub struct Test(pub Retained<NSPanel>);

    impl Test {
        pub fn new(colour: [f64; 4]) -> Test {
            let mtm = MainThreadMarker::new().unwrap();
            let style = NSWindowStyleMask::Titled
                | NSWindowStyleMask::FullSizeContentView
                | NSWindowStyleMask::NonactivatingPanel;
            let rect = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(100.0, 100.0));
            let panel = NSPanel::initWithContentRect_styleMask_backing_defer(
                NSPanel::alloc(mtm),
                rect,
                style,
                NSBackingStoreType::Buffered,
                false,
            );
            unsafe { panel.setReleasedWhenClosed(false) };
            let this = Test(panel);
            this.fill(colour);
            this
        }

        /// (An overlay's own background is clear, so fill it after it's made one.)
        pub fn fill(&self, [r, g, b, a]: [f64; 4]) {
            self.0.setBackgroundColor(Some(&NSColor::colorWithSRGBRed_green_blue_alpha(r, g, b, a)));
        }

        pub fn handle(&self) -> Handle {
            unsafe { Handle::new(Retained::as_ptr(&self.0) as *mut _) }.unwrap()
        }
    }

    impl Drop for Test {
        fn drop(&mut self) {
            self.0.close();
        }
    }
}

#[cfg(windows)]
mod native {
    use super::*;
    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows_sys::Win32::Graphics::Gdi::{CreateSolidBrush, InvalidateRect};
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GCLP_HBRBACKGROUND, MSG, PM_REMOVE,
        PeekMessageW, RegisterClassW, SetClassLongPtrW, TranslateMessage, WNDCLASSW, WS_POPUP,
    };

    pub fn begin() {
        unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    }

    pub fn pump() {
        unsafe {
            let mut message: MSG = std::mem::zeroed();
            while PeekMessageW(&mut message, std::ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
                TranslateMessage(&message);
                DispatchMessageW(&message);
            }
        }
        std::thread::sleep(Duration::from_millis(5));
    }

    unsafe extern "system" fn procedure(window: HWND, message: u32, w: WPARAM, l: LPARAM) -> LRESULT {
        unsafe { DefWindowProcW(window, message, w, l) }
    }

    /// A window filled with one colour, not shown yet.
    pub struct Test(pub HWND);

    impl Test {
        pub fn new(colour: [f64; 4]) -> Test {
            use std::sync::atomic::{AtomicU32, Ordering};
            static MADE: AtomicU32 = AtomicU32::new(0);
            // (a class each: the colour is the class's)
            let class = format!("LightairExample{}\0", MADE.fetch_add(1, Ordering::Relaxed));
            let class: Vec<u16> = class.encode_utf16().collect();
            unsafe {
                let instance = GetModuleHandleW(std::ptr::null());
                let mut described: WNDCLASSW = std::mem::zeroed();
                described.lpfnWndProc = Some(procedure);
                described.hInstance = instance;
                described.lpszClassName = class.as_ptr();
                RegisterClassW(&described);
                let none = std::ptr::null_mut();
                let name = class.as_ptr();
                let window = CreateWindowExW(0, name, name, WS_POPUP, 0, 0, 100, 100, none, none, instance, none);
                let this = Test(window);
                this.fill(colour);
                this
            }
        }

        pub fn fill(&self, [r, g, b, _]: [f64; 4]) {
            let part = |v: f64, by: u32| ((v * 255.0) as u32) << by;
            unsafe {
                let brush = CreateSolidBrush(part(r, 0) | part(g, 8) | part(b, 16));
                SetClassLongPtrW(self.0, GCLP_HBRBACKGROUND, brush as isize);
                InvalidateRect(self.0, std::ptr::null(), 1);
            }
        }

        pub fn handle(&self) -> Handle {
            unsafe { Handle::new(self.0) }.unwrap()
        }
    }

    impl Drop for Test {
        fn drop(&mut self) {
            unsafe { DestroyWindow(self.0) };
        }
    }
}

#[cfg(not(any(target_os = "macos", windows)))]
mod native {
    use super::*;

    pub fn begin() {}

    pub fn pump() {
        std::thread::sleep(Duration::from_millis(5));
    }

    pub struct Test;

    impl Test {
        pub fn new(_: [f64; 4]) -> Test {
            Test
        }
        pub fn fill(&self, _: [f64; 4]) {}
        pub fn handle(&self) -> Handle {
            unimplemented!("no windows here")
        }
    }
}

/// The middle of the main display, `w` by `h`.
pub fn middle(w: f64, h: f64) -> Frame {
    let main = lightair_platform::overlay::displays().first().map(|d| d.work).unwrap_or_default();
    Frame::new(main.x + (main.w - w) / 2.0, main.y + (main.h - h) / 2.0, w, h)
}
