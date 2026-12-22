//! Overlays with window styles and display affinity, windows under a point front to back.

use std::cell::Cell;
use std::collections::HashMap;
use std::ffi::c_void;

use windows_sys::Win32::Foundation::{CloseHandle, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Dwm::{
    DWMWA_BORDER_COLOR, DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS, DWMWA_TRANSITIONS_FORCEDISABLED,
    DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_DONOTROUND, DwmGetWindowAttribute, DwmSetWindowAttribute,
};
use windows_sys::Win32::Graphics::Gdi::{
    DISPLAY_DEVICEW, EnumDisplayDevicesW, EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFOEXW,
};
use windows_sys::Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RegGetValueW};
use windows_sys::Win32::System::Threading::{
    OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows_sys::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows_sys::Win32::UI::Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    EDD_GET_DEVICE_INTERFACE_NAME, EnumWindows, GWL_EXSTYLE, GetClassNameW, GetWindowLongPtrW, GetWindowTextW,
    GetWindowThreadProcessId, HWND_TOPMOST, IsIconic, IsWindow, IsWindowVisible, LWA_ALPHA, MA_NOACTIVATE, SW_HIDE,
    SW_SHOWNOACTIVATE, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SetForegroundWindow,
    SetLayeredWindowAttributes, SetWindowDisplayAffinity, SetWindowLongPtrW, SetWindowPos, ShowWindow,
    WDA_EXCLUDEFROMCAPTURE, WM_MOUSEACTIVATE, WM_NCDESTROY, WS_EX_APPWINDOW, WS_EX_LAYERED, WS_EX_NOACTIVATE,
    WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT, WindowFromPoint,
};

use super::{Display, Frame, Options, SMALLEST, Window};

#[derive(Clone)]
pub struct Handle(HWND);

impl Handle {
    pub unsafe fn new(raw: *mut c_void) -> Option<Handle> {
        (unsafe { IsWindow(raw) } != 0).then_some(Handle(raw))
    }

    /// The window, while it's open.
    pub fn get(&self) -> Option<HWND> {
        (unsafe { IsWindow(self.0) } != 0).then_some(self.0)
    }
}

/// Windows' build number.
fn build() -> u32 {
    let wide = |s: &str| s.encode_utf16().chain([0]).collect::<Vec<u16>>();
    let (key, value) = (wide(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion"), wide("CurrentBuildNumber"));
    let mut text = [0u16; 32];
    let mut bytes = size_of_val(&text) as u32;
    let read = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            key.as_ptr(),
            value.as_ptr(),
            RRF_RT_REG_SZ,
            std::ptr::null_mut(),
            text.as_mut_ptr() as *mut c_void,
            &mut bytes,
        )
    };
    if read != 0 {
        return 0;
    }
    from_wide(&text).parse().unwrap_or(0)
}

/// Text up to its first zero.
fn from_wide(text: &[u16]) -> String {
    String::from_utf16_lossy(&text[..text.iter().position(|c| *c == 0).unwrap_or(text.len())])
}

/// Which of the window's subclasses is ours.
const SUBCLASS: usize = 0x4C41_4F56;

/// Keeps a click on the window from bringing it to the front, whatever the toolkit answers.
unsafe extern "system" fn stay_behind(
    window: HWND,
    message: u32,
    w: WPARAM,
    l: LPARAM,
    id: usize,
    _: usize,
) -> LRESULT {
    unsafe {
        if message == WM_MOUSEACTIVATE {
            return MA_NOACTIVATE as LRESULT;
        }
        if message == WM_NCDESTROY {
            RemoveWindowSubclass(window, Some(stay_behind), id);
        }
        DefSubclassProc(window, message, w, l)
    }
}

pub struct Overlay {
    window: Handle,
    keys: bool,
    uncaptured: bool,
    through: Cell<bool>,
}

impl Overlay {
    pub fn new(handle: &Handle, options: Options) -> Option<Overlay> {
        let window = handle.get()?;
        unsafe {
            // out of every capture, before it's layered; older Windows would black it out instead
            // (documented: before build 19041 this is WDA_MONITOR)
            let uncaptured =
                !options.captured && build() >= 19041 && SetWindowDisplayAffinity(window, WDA_EXCLUDEFROMCAPTURE) != 0;
            if !options.captured && !uncaptured {
                tracing::warn!("this Windows can't leave a window out of captures");
            }

            // a tool window is on every virtual desktop, and not in the taskbar or Alt+Tab
            let mut style = GetWindowLongPtrW(window, GWL_EXSTYLE) as u32;
            style = (style | WS_EX_TOOLWINDOW) & !(WS_EX_APPWINDOW | WS_EX_NOACTIVATE);
            if !options.keys {
                style |= WS_EX_NOACTIVATE;
                SetWindowSubclass(window, Some(stay_behind), SUBCLASS, 0);
            }
            SetWindowLongPtrW(window, GWL_EXSTYLE, style as isize);

            // square corners, no edge and no opening animation (Windows 11; ignored before)
            let (square, no_edge, on) = (DWMWCP_DONOTROUND, 0xFFFF_FFFEu32, 1i32);
            let set = |what: i32, value: *const c_void| {
                DwmSetWindowAttribute(window, what as u32, value, 4);
            };
            set(DWMWA_WINDOW_CORNER_PREFERENCE, &square as *const _ as *const c_void);
            set(DWMWA_BORDER_COLOR, &no_edge as *const _ as *const c_void);
            set(DWMWA_TRANSITIONS_FORCEDISABLED, &on as *const _ as *const c_void);

            SetWindowPos(window, HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_FRAMECHANGED);
            let this = Overlay { window: handle.clone(), keys: options.keys, uncaptured, through: Cell::new(false) };
            this.set_click_through(options.click_through);
            Some(this)
        }
    }

    pub fn uncaptured(&self) -> bool {
        self.uncaptured
    }

    pub fn set_click_through(&self, through: bool) {
        let Some(window) = self.window.get() else { return };
        if self.through.replace(through) == through {
            return;
        }
        unsafe {
            let style = GetWindowLongPtrW(window, GWL_EXSTYLE) as u32;
            if through {
                // clicks pass only through a layered window, which shows only once its opacity is set
                SetWindowLongPtrW(window, GWL_EXSTYLE, (style | WS_EX_LAYERED | WS_EX_TRANSPARENT) as isize);
                SetLayeredWindowAttributes(window, 0, 255, LWA_ALPHA);
            } else {
                SetWindowLongPtrW(window, GWL_EXSTYLE, (style & !WS_EX_TRANSPARENT) as isize);
            }
        }
    }

    pub fn place(&self, frame: Frame) {
        let Some(window) = self.window.get() else { return };
        let (x, y) = (frame.x.round() as i32, frame.y.round() as i32);
        let (w, h) = (frame.w.round() as i32, frame.h.round() as i32);
        unsafe { SetWindowPos(window, HWND_TOPMOST, x, y, w, h, SWP_NOACTIVATE) };
    }

    pub fn show(&self) {
        let Some(window) = self.window.get() else { return };
        unsafe {
            ShowWindow(window, SW_SHOWNOACTIVATE);
            SetWindowPos(window, HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
        }
    }

    pub fn hide(&self) {
        if let Some(window) = self.window.get() {
            unsafe { ShowWindow(window, SW_HIDE) };
        }
    }

    pub fn focus(&self) {
        self.show();
        if let Some(window) = self.window.get().filter(|_| self.keys) {
            unsafe { SetForegroundWindow(window) };
        }
    }
}

impl Drop for Overlay {
    fn drop(&mut self) {
        if let Some(window) = self.window.get() {
            unsafe { RemoveWindowSubclass(window, Some(stay_behind), SUBCLASS) };
        }
    }
}

fn frame(r: &RECT) -> Frame {
    Frame::new(r.left as f64, r.top as f64, (r.right - r.left) as f64, (r.bottom - r.top) as f64)
}

unsafe extern "system" fn add_monitor(monitor: HMONITOR, _: HDC, _: *mut RECT, list: LPARAM) -> i32 {
    let list = unsafe { &mut *(list as *mut Vec<HMONITOR>) };
    list.push(monitor);
    1
}

pub fn displays() -> Vec<Display> {
    let mut monitors: Vec<HMONITOR> = Vec::new();
    unsafe {
        EnumDisplayMonitors(
            std::ptr::null_mut(),
            std::ptr::null(),
            Some(add_monitor),
            &mut monitors as *mut Vec<HMONITOR> as LPARAM,
        )
    };
    let mut out = Vec::new();
    for monitor in monitors {
        let mut info: MONITORINFOEXW = unsafe { std::mem::zeroed() };
        info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
        if unsafe { GetMonitorInfoW(monitor, &mut info as *mut MONITORINFOEXW as *mut _) } == 0 {
            continue;
        }
        // its device path, as captures name displays
        let mut device: DISPLAY_DEVICEW = unsafe { std::mem::zeroed() };
        device.cb = size_of::<DISPLAY_DEVICEW>() as u32;
        let found =
            unsafe { EnumDisplayDevicesW(info.szDevice.as_ptr(), 0, &mut device, EDD_GET_DEVICE_INTERFACE_NAME) } != 0;
        let path = if found { from_wide(&device.DeviceID) } else { String::new() };
        let (mut dpi, mut dpi_y) = (96u32, 96u32);
        unsafe { GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi, &mut dpi_y) };
        out.push(Display {
            id: if path.is_empty() { from_wide(&info.szDevice) } else { path },
            frame: frame(&info.monitorInfo.rcMonitor),
            work: frame(&info.monitorInfo.rcWork),
            scale: dpi.max(1) as f64 / 96.0,
            notch: None,
            // MONITORINFOF_PRIMARY
            main: info.monitorInfo.dwFlags & 1 != 0,
        });
    }
    out
}

/// The desktop, the taskbars and the shell's own surfaces, by window class.
const SHELL: [&str; 7] = [
    "Progman",
    "WorkerW",
    "Shell_TrayWnd",
    "Shell_SecondaryTrayWnd",
    "NotifyIconOverflowWindow",
    "TopLevelWindowForOverflowXamlIsland",
    "XamlExplorerHostIslandWindow",
];

/// Whether what a click at a point would hit is a window of ours.
pub(crate) fn own_at(x: f64, y: f64) -> bool {
    let mut pid = 0u32;
    unsafe {
        let window = WindowFromPoint(POINT { x: x.floor() as i32, y: y.floor() as i32 });
        GetWindowThreadProcessId(window, &mut pid);
    }
    pid == std::process::id()
}

/// What's looked for among the windows, front to back.
struct Search {
    at: POINT,
    found: Option<(HWND, RECT, u32)>,
}

fn attribute<T>(window: HWND, what: i32, value: &mut T) -> bool {
    let value = value as *mut T as *mut c_void;
    unsafe { DwmGetWindowAttribute(window, what as u32, value, size_of::<T>() as u32) == 0 }
}

unsafe extern "system" fn each(window: HWND, search: LPARAM) -> i32 {
    let search = unsafe { &mut *(search as *mut Search) };
    unsafe {
        if IsWindowVisible(window) == 0 || IsIconic(window) != 0 {
            return 1;
        }
        let style = GetWindowLongPtrW(window, GWL_EXSTYLE) as u32;
        if style & (WS_EX_TOOLWINDOW | WS_EX_TRANSPARENT) != 0 {
            return 1;
        }
        // (without the invisible borders it's resized by)
        let mut r: RECT = std::mem::zeroed();
        if !attribute(window, DWMWA_EXTENDED_FRAME_BOUNDS, &mut r) {
            return 1;
        }
        let f = frame(&r);
        if !f.contains(search.at.x as f64, search.at.y as f64) || f.w < SMALLEST || f.h < SMALLEST {
            return 1;
        }
        // on another virtual desktop, or a suspended app
        let mut cloaked = 0u32;
        if attribute(window, DWMWA_CLOAKED, &mut cloaked) && cloaked != 0 {
            return 1;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(window, &mut pid);
        if pid == std::process::id() {
            return 1;
        }
        let mut class = [0u16; 128];
        GetClassNameW(window, class.as_mut_ptr(), class.len() as i32);
        if SHELL.contains(&from_wide(&class).as_str()) {
            return 1;
        }
        search.found = Some((window, r, pid));
        0
    }
}

#[derive(Default)]
pub struct WindowFinder {
    /// Each process's program, by its full path.
    programs: HashMap<u32, Option<String>>,
}

impl WindowFinder {
    pub fn at(&mut self, x: f64, y: f64) -> Option<Window> {
        let mut search = Search { at: POINT { x: x.floor() as i32, y: y.floor() as i32 }, found: None };
        unsafe { EnumWindows(Some(each), &mut search as *mut Search as LPARAM) };
        let (window, r, pid) = search.found?;
        let mut title = [0u16; 512];
        unsafe { GetWindowTextW(window, title.as_mut_ptr(), title.len() as i32) };
        let path = self.programs.entry(pid).or_insert_with(|| program(pid)).clone();
        let file = path.as_deref().and_then(|p| p.rsplit('\\').next()).unwrap_or("");
        let name = match file.len().checked_sub(4).and_then(|n| Some((file.get(..n)?, file.get(n..)?))) {
            Some((name, end)) if end.eq_ignore_ascii_case(".exe") => name,
            _ => file,
        };
        Some(Window {
            id: window as usize as u32,
            title: from_wide(&title),
            app: name.to_string(),
            app_id: path,
            pid: pid as i32,
            frame: frame(&r),
        })
    }
}

/// The full path of a process's program.
fn program(pid: u32) -> Option<String> {
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if process.is_null() {
            return None;
        }
        let mut path = [0u16; 1024];
        let mut len = path.len() as u32;
        let read = QueryFullProcessImageNameW(process, PROCESS_NAME_WIN32, path.as_mut_ptr(), &mut len) != 0;
        CloseHandle(process);
        read.then(|| String::from_utf16_lossy(&path[..len as usize]))
    }
}
