//! The icon by the clock: a shell notification icon, with the hidden window its messages come to.

use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::rc::Rc;

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW};
use windows_sys::Win32::System::SystemInformation::GetTickCount64;
use windows_sys::Win32::UI::HiDpi::{GetDpiForWindow, GetSystemMetricsForDpi};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetDoubleClickTime;
use windows_sys::Win32::UI::Shell::{
    NIF_ICON, NIF_MESSAGE, NIF_SHOWTIP, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NIM_SETVERSION, NIN_SELECT,
    NOTIFYICON_VERSION_4, NOTIFYICONDATAW, NOTIFYICONIDENTIFIER, Shell_NotifyIconGetRect, Shell_NotifyIconW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreateIcon, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyIcon, DestroyMenu, DestroyWindow,
    FindWindowW, GWLP_USERDATA, GetForegroundWindow, GetWindowLongPtrW, HICON, MF_CHECKED, MF_GRAYED, MF_SEPARATOR,
    MF_STRING, PostMessageW, RegisterClassW, RegisterWindowMessageW, SM_CXSMICON, SetForegroundWindow,
    SetWindowLongPtrW, TPM_BOTTOMALIGN, TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON, TrackPopupMenuEx, WM_APP,
    WM_CONTEXTMENU, WM_DISPLAYCHANGE, WM_DPICHANGED, WM_NCDESTROY, WM_NULL, WM_SETTINGCHANGE, WM_USER, WNDCLASSW,
    WS_EX_TOOLWINDOW, WS_POPUP,
};

use super::{Event, Look, Row, State, guarded, tray_picture};
use crate::overlay::Frame;

type Handler = Rc<dyn Fn(Event)>;

/// What the shell sends us about the icon.
const NOTIFY: u32 = WM_APP + 1;
/// The icon's number among this window's.
const ICON: u32 = 1;
/// Picked with the keyboard (NINF_KEY beside NIN_SELECT).
const NIN_KEYSELECT: u32 = WM_USER + 1;

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

struct Inner {
    window: Cell<HWND>,
    handler: Handler,
    rows: RefCell<Vec<Row>>,
    look: Cell<Look>,
    tip: RefCell<String>,
    /// The picture shown, and what it was drawn for: the colours, the taskbar's theme and size.
    icon: Cell<HICON>,
    drawn: Cell<Option<(bool, bool, bool, usize)>>,
    /// Sent to every window when Explorer starts again, its icons gone.
    taskbar_created: u32,
    /// When the last click came, to take a double click as one.
    clicked: Cell<u64>,
}

pub struct StatusItem {
    inner: Rc<Inner>,
}

impl StatusItem {
    pub fn new(handler: Handler) -> Option<StatusItem> {
        unsafe {
            let instance = GetModuleHandleW(std::ptr::null());
            let class = wide("LightairStatusItem");
            let mut described: WNDCLASSW = std::mem::zeroed();
            described.lpfnWndProc = Some(procedure);
            described.hInstance = instance;
            described.lpszClassName = class.as_ptr();
            // (fails when it's registered already: fine)
            RegisterClassW(&described);
            let taskbar_created = wide("TaskbarCreated");
            let inner = Rc::new(Inner {
                window: Cell::new(std::ptr::null_mut()),
                handler,
                rows: RefCell::default(),
                look: Cell::new(Look { state: State::Ready, live: false }),
                tip: RefCell::new("Lightair".into()),
                icon: Cell::new(std::ptr::null_mut()),
                drawn: Cell::new(None),
                taskbar_created: RegisterWindowMessageW(taskbar_created.as_ptr()),
                clicked: Cell::new(0),
            });
            // (never shown; a message-only window wouldn't hear that Explorer started again)
            let window = CreateWindowExW(
                WS_EX_TOOLWINDOW,
                class.as_ptr(),
                class.as_ptr(),
                WS_POPUP,
                0,
                0,
                0,
                0,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                instance,
                std::ptr::null(),
            );
            if window.is_null() {
                return None;
            }
            inner.window.set(window);
            SetWindowLongPtrW(window, GWLP_USERDATA, Rc::into_raw(inner.clone()) as isize);
            // (it can fail while Explorer is starting, which then says so and we add it)
            inner.add();
            Some(StatusItem { inner })
        }
    }

    pub fn set(&self, look: Look) {
        self.inner.look.set(look);
        self.inner.refresh();
    }

    pub fn set_tip(&self, tip: &str) {
        if *self.inner.tip.borrow() == tip {
            return;
        }
        tip.clone_into(&mut self.inner.tip.borrow_mut());
        self.inner.send(NIM_MODIFY, NIF_TIP | NIF_SHOWTIP);
    }

    pub fn set_menu(&self, rows: Vec<Row>) {
        *self.inner.rows.borrow_mut() = rows;
    }

    pub fn place(&self) -> Option<Frame> {
        self.inner.place()
    }

    pub fn shows_time(&self) -> bool {
        false
    }
}

impl Drop for StatusItem {
    fn drop(&mut self) {
        self.inner.send(NIM_DELETE, 0);
        unsafe {
            DestroyWindow(self.inner.window.replace(std::ptr::null_mut()));
            DestroyIcon(self.inner.icon.replace(std::ptr::null_mut()));
        }
    }
}

impl Inner {
    fn send(&self, what: u32, flags: u32) -> bool {
        let mut data: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
        data.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
        data.hWnd = self.window.get();
        data.uID = ICON;
        data.uFlags = flags;
        data.uCallbackMessage = NOTIFY;
        data.hIcon = self.icon.get();
        // (up to 127, and a zero)
        let last = data.szTip.len() - 1;
        for (to, from) in data.szTip[..last].iter_mut().zip(self.tip.borrow().encode_utf16()) {
            *to = from;
        }
        data.Anonymous.uVersion = NOTIFYICON_VERSION_4;
        unsafe { Shell_NotifyIconW(what, &data) != 0 }
    }

    /// Puts the icon there (again).
    fn add(&self) {
        self.draw();
        if self.send(NIM_ADD, NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP) {
            self.send(NIM_SETVERSION, 0);
        }
    }

    /// Shows the look as it should be now, when that's another picture.
    fn refresh(&self) {
        if self.draw() {
            self.send(NIM_MODIFY, NIF_ICON);
        }
    }

    /// Draws the picture when it changed: by its colours, the taskbar's theme or its size (never by the
    /// time, which isn't in it).
    fn draw(&self) -> bool {
        let look = self.look.get();
        let red = matches!(look.state, State::Recording(_) | State::Countdown(_));
        let (light, px) = (light_taskbar(), icon_size());
        let wanted = Some((red, look.live, light, px));
        if self.drawn.get() == wanted {
            return false;
        }
        let mut pixels = tray_picture(look, light, px);
        for p in pixels.as_chunks_mut::<4>().0 {
            p.swap(0, 2);
        }
        // (one bit a pixel in rows of whole words; the picture's own opacity decides)
        let mask = vec![0u8; px.div_ceil(16) * 2 * px];
        let icon =
            unsafe { CreateIcon(std::ptr::null_mut(), px as i32, px as i32, 1, 32, mask.as_ptr(), pixels.as_ptr()) };
        if icon.is_null() {
            return false;
        }
        self.drawn.set(wanted);
        unsafe { DestroyIcon(self.icon.replace(icon)) };
        true
    }

    fn place(&self) -> Option<Frame> {
        let mut which: NOTIFYICONIDENTIFIER = unsafe { std::mem::zeroed() };
        which.cbSize = size_of::<NOTIFYICONIDENTIFIER>() as u32;
        which.hWnd = self.window.get();
        which.uID = ICON;
        let mut r = RECT { left: 0, top: 0, right: 0, bottom: 0 };
        (unsafe { Shell_NotifyIconGetRect(&which, &mut r) } == 0)
            .then(|| Frame::new(r.left as f64, r.top as f64, (r.right - r.left) as f64, (r.bottom - r.top) as f64))
    }

    /// `at`: where the shell says the click was.
    fn on_notify(&self, what: u32, at: POINT) {
        let place = || self.place().unwrap_or(Frame::new(at.x as f64, at.y as f64, 0.0, 0.0));
        match what {
            NIN_SELECT | NIN_KEYSELECT => {
                // a double click, and Return, come as two
                let now = unsafe { GetTickCount64() };
                let before = self.clicked.replace(now);
                if now.wrapping_sub(before) > unsafe { GetDoubleClickTime() } as u64 {
                    (self.handler)(Event::Click { at: place() });
                }
            }
            WM_CONTEXTMENU => {
                (self.handler)(Event::RightClick { at: place() });
                let rows = self.rows.borrow().clone();
                if !rows.is_empty() && !self.window.get().is_null() {
                    self.open_menu(&rows, at);
                }
            }
            _ => {}
        }
    }

    fn open_menu(&self, rows: &[Row], at: POINT) {
        let window = self.window.get();
        let picked = unsafe {
            let menu = CreatePopupMenu();
            if menu.is_null() {
                return;
            }
            // (numbered from 1: 0 says nothing was picked)
            for (k, row) in rows.iter().enumerate() {
                let Row::Item(item) = row else {
                    AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
                    continue;
                };
                let mut text = item.title.replace('&', "&&");
                if !item.shortcut.is_empty() {
                    text = format!("{text}\t{}", item.shortcut);
                }
                let text = wide(&text);
                let checked = if item.checked { MF_CHECKED } else { 0 };
                let grey = if item.enabled { 0 } else { MF_GRAYED };
                AppendMenuW(menu, MF_STRING | checked | grey, k + 1, text.as_ptr());
            }
            // A menu closes at a click elsewhere only when its window is in front, and the app that was
            // comes back after.
            let front = GetForegroundWindow();
            SetForegroundWindow(window);
            let flags = TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON | TPM_BOTTOMALIGN;
            let picked = TrackPopupMenuEx(menu, flags, at.x, at.y, window, std::ptr::null());
            if !front.is_null() && GetForegroundWindow() == window {
                SetForegroundWindow(front);
            }
            PostMessageW(window, WM_NULL, 0, 0);
            DestroyMenu(menu);
            picked
        };
        if let Some(Row::Item(item)) = (picked as usize).checked_sub(1).and_then(|k| rows.get(k)) {
            (self.handler)(Event::Picked(item.id));
        }
    }
}

unsafe extern "system" fn procedure(window: HWND, message: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    unsafe {
        let raw = GetWindowLongPtrW(window, GWLP_USERDATA) as *const Inner;
        if raw.is_null() {
            return DefWindowProcW(window, message, w, l);
        }
        if message == WM_NCDESTROY {
            SetWindowLongPtrW(window, GWLP_USERDATA, 0);
            drop(Rc::from_raw(raw));
            return DefWindowProcW(window, message, w, l);
        }
        // (held here: the handler may drop the icon, and its window with it)
        Rc::increment_strong_count(raw);
        let inner = Rc::from_raw(raw);
        guarded(|| match message {
            NOTIFY => {
                let at = POINT { x: w as i16 as i32, y: (w >> 16) as i16 as i32 };
                inner.on_notify(l as u32 & 0xFFFF, at);
            }
            WM_SETTINGCHANGE | WM_DISPLAYCHANGE | WM_DPICHANGED => inner.refresh(),
            m if m == inner.taskbar_created => inner.add(),
            _ => {}
        });
        DefWindowProcW(window, message, w, l)
    }
}

/// Whether the taskbar is light (its own setting, apart from the apps').
fn light_taskbar() -> bool {
    let key = wide(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize");
    let value = wide("SystemUsesLightTheme");
    let (mut light, mut bytes) = (0u32, 4u32);
    let read = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            key.as_ptr(),
            value.as_ptr(),
            RRF_RT_REG_DWORD,
            std::ptr::null_mut(),
            &mut light as *mut u32 as *mut c_void,
            &mut bytes,
        )
    };
    read == 0 && light != 0
}

/// How many pixels across an icon is on the main taskbar.
fn icon_size() -> usize {
    let class = wide("Shell_TrayWnd");
    unsafe {
        let taskbar = FindWindowW(class.as_ptr(), std::ptr::null());
        let dpi = if taskbar.is_null() { 96 } else { GetDpiForWindow(taskbar).max(96) };
        GetSystemMetricsForDpi(SM_CXSMICON, dpi).clamp(16, 256) as usize
    }
}
