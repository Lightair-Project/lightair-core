//! Dragging a file out through OLE, with the shell's own data object and drag picture.

use std::cell::RefCell;
use std::ffi::c_void;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use windows_sys::Win32::Foundation::{DRAGDROP_S_DROP, HWND, LPARAM, LRESULT, POINT, SIZE, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateDIBSection, DIB_RGB_COLORS, DeleteObject, HBITMAP,
};
use windows_sys::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Ole::{DROPEFFECT_COPY, DROPEFFECT_NONE, OleInitialize, OleUninitialize};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, ReleaseCapture, VK_LBUTTON, VK_RBUTTON};
use windows_sys::Win32::UI::Shell::{
    BHID_DataObject, CLSID_DragDropHelper, SHCreateItemFromParsingName, SHDRAGIMAGE, SHDoDragDrop,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GetCursorPos, GetSystemMetrics, HWND_MESSAGE, PostMessageW,
    RegisterClassW, SM_SWAPBUTTON, SendMessageW, WM_APP, WM_LBUTTONUP, WNDCLASSW,
};
use windows_sys::core::{GUID, HRESULT};

use super::{Done, Ended, Picture, dropped};
use crate::status_item::guarded;

const IID_ISHELL_ITEM: GUID = GUID::from_u128(0x43826d1e_e718_42ee_bc55_a1e261c37bfe);
const IID_IDATA_OBJECT: GUID = GUID::from_u128(0x0000010e_0000_0000_c000_000000000046);
const IID_IDRAG_SOURCE_HELPER: GUID = GUID::from_u128(0xde5bf786_477a_11d2_839d_00c04fd918d0);

/// Tells our window to begin the drag that waits.
const BEGIN: u32 = WM_APP + 1;

struct Waiting {
    window: crate::overlay::NativeHandle,
    path: PathBuf,
    picture: Option<Picture>,
    done: Done,
}

thread_local! {
    /// The drag that waits to begin, and whether one is on.
    static WAITING: RefCell<Option<Waiting>> = const { RefCell::new(None) };
    static ON: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// A COM object of someone else's, let go when dropped.
struct Object(*mut c_void);

impl Object {
    /// The function at a place in its table.
    ///
    /// # Safety
    /// `F` is that function's type.
    unsafe fn function<F: Copy>(&self, place: usize) -> F {
        const { assert!(size_of::<F>() == size_of::<*const c_void>()) };
        unsafe {
            let table = *(self.0 as *const *const *const c_void);
            std::mem::transmute_copy(&*table.add(place))
        }
    }
}

impl Drop for Object {
    fn drop(&mut self) {
        // IUnknown::Release
        unsafe { self.function::<unsafe extern "system" fn(*mut c_void) -> u32>(2)(self.0) };
    }
}

fn button_down() -> bool {
    // (the state is by the physical button)
    let key = if unsafe { GetSystemMetrics(SM_SWAPBUTTON) } != 0 { VK_RBUTTON } else { VK_LBUTTON };
    unsafe { GetAsyncKeyState(key as i32) < 0 }
}

pub fn start(window: &crate::overlay::NativeHandle, path: &Path, picture: Option<Picture>, done: Done) -> bool {
    if window.get().is_none() || ON.get() || !button_down() {
        return false;
    }
    // OLE runs the drag in a message loop of its own until it's over. Begun from a message of ours, that
    // loop is outside whatever the toolkit is doing now.
    unsafe {
        let instance = GetModuleHandleW(std::ptr::null());
        let class: Vec<u16> = "LightairFileDrag\0".encode_utf16().collect();
        let mut described: WNDCLASSW = std::mem::zeroed();
        described.lpfnWndProc = Some(procedure);
        described.hInstance = instance;
        described.lpszClassName = class.as_ptr();
        // (fails when it's registered already: fine)
        RegisterClassW(&described);
        let ours = CreateWindowExW(
            0,
            class.as_ptr(),
            std::ptr::null(),
            0,
            0,
            0,
            0,
            0,
            HWND_MESSAGE,
            std::ptr::null_mut(),
            instance,
            std::ptr::null(),
        );
        if ours.is_null() {
            return false;
        }
        WAITING.set(Some(Waiting { window: window.clone(), path: path.to_path_buf(), picture, done }));
        ON.set(true);
        if PostMessageW(ours, BEGIN, 0, 0) == 0 {
            WAITING.take();
            ON.set(false);
            DestroyWindow(ours);
            return false;
        }
    }
    true
}

unsafe extern "system" fn procedure(window: HWND, message: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    if message != BEGIN {
        return unsafe { DefWindowProcW(window, message, w, l) };
    }
    unsafe { DestroyWindow(window) };
    if let Some(Waiting { window, path, picture, done }) = WAITING.take() {
        let ended = guarded(|| drag(&path, picture.as_ref())).unwrap_or(Ended::Cancelled);
        ON.set(false);
        if let Some(window) = window.get() {
            // the button is up, far outside the window
            let far = ((-32000i16 as u16 as u32) << 16 | -32000i16 as u16 as u32) as i32 as LPARAM;
            unsafe { SendMessageW(window, WM_LBUTTONUP, 0, far) };
        }
        guarded(|| done(ended));
    }
    0
}

/// Drags the file until it's dropped or cancelled.
fn drag(path: &Path, picture: Option<&Picture>) -> Ended {
    if !button_down() {
        return Ended::Cancelled;
    }
    unsafe {
        // (counted: fine when the toolkit did it already)
        let ole = OleInitialize(std::ptr::null()) >= 0;
        let ended = drag_with_ole(path, picture);
        if ole {
            OleUninitialize();
        }
        ended
    }
}

unsafe fn drag_with_ole(path: &Path, picture: Option<&Picture>) -> Ended {
    unsafe {
        let Some(data) = data_object(path) else {
            tracing::warn!("dragging a file out: the shell has no data for it");
            return Ended::Cancelled;
        };
        if let Some(picture) = picture {
            set_picture(&data, picture);
        }
        ReleaseCapture();
        let mut effect = DROPEFFECT_NONE;
        // (with no drop source given, the shell's own: Esc cancels, letting go drops. Copy only: a move
        // would take the recording out of its folder)
        let result = SHDoDragDrop(std::ptr::null_mut(), data.0, std::ptr::null_mut(), DROPEFFECT_COPY, &mut effect);
        let mut at = POINT { x: 0, y: 0 };
        GetCursorPos(&mut at);
        if result == DRAGDROP_S_DROP && effect != DROPEFFECT_NONE {
            dropped(at.x as f64, at.y as f64)
        } else {
            Ended::Cancelled
        }
    }
}

/// The shell's data object for a file, as Explorer drags it.
unsafe fn data_object(path: &Path) -> Option<Object> {
    type BindToHandler =
        unsafe extern "system" fn(*mut c_void, *mut c_void, *const GUID, *const GUID, *mut *mut c_void) -> HRESULT;
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    unsafe {
        let mut item = std::ptr::null_mut();
        if SHCreateItemFromParsingName(wide.as_ptr(), std::ptr::null_mut(), &IID_ISHELL_ITEM, &mut item) < 0
            || item.is_null()
        {
            return None;
        }
        let item = Object(item);
        let mut data = std::ptr::null_mut();
        let bind: BindToHandler = item.function(3);
        let bound = bind(item.0, std::ptr::null_mut(), &BHID_DataObject, &IID_IDATA_OBJECT, &mut data);
        (bound >= 0 && !data.is_null()).then_some(Object(data))
    }
}

/// Has the shell show a picture under the pointer.
unsafe fn set_picture(data: &Object, picture: &Picture) {
    type InitializeFromBitmap = unsafe extern "system" fn(*mut c_void, *const SHDRAGIMAGE, *mut c_void) -> HRESULT;
    unsafe {
        let mut helper = std::ptr::null_mut();
        let made = CoCreateInstance(
            &CLSID_DragDropHelper,
            std::ptr::null_mut(),
            CLSCTX_INPROC_SERVER,
            &IID_IDRAG_SOURCE_HELPER,
            &mut helper,
        );
        if made < 0 || helper.is_null() {
            return;
        }
        let helper = Object(helper);
        let Some(bitmap) = bitmap(picture) else { return };
        let mut image: SHDRAGIMAGE = std::mem::zeroed();
        image.sizeDragImage = SIZE { cx: picture.width as i32, cy: picture.height as i32 };
        let hold = |v: f64| (v * picture.scale).round() as i32;
        image.ptOffset = POINT { x: hold(picture.grab.0), y: hold(picture.grab.1) };
        image.hbmpDragImage = bitmap;
        // CLR_NONE: its own opacity is used
        image.crColorKey = 0xFFFF_FFFF;
        let set: InitializeFromBitmap = helper.function(3);
        if set(helper.0, &image, data.0) < 0 {
            // (taken over by the shell only when it worked)
            DeleteObject(bitmap);
        }
    }
}

/// The picture as the shell takes it: premultiplied BGRA, from the top.
unsafe fn bitmap(picture: &Picture) -> Option<HBITMAP> {
    unsafe {
        let mut info: BITMAPINFO = std::mem::zeroed();
        info.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as u32;
        info.bmiHeader.biWidth = picture.width as i32;
        info.bmiHeader.biHeight = -(picture.height as i32);
        info.bmiHeader.biPlanes = 1;
        info.bmiHeader.biBitCount = 32;
        info.bmiHeader.biCompression = BI_RGB;
        let mut bits = std::ptr::null_mut();
        let bitmap = CreateDIBSection(std::ptr::null_mut(), &info, DIB_RGB_COLORS, &mut bits, std::ptr::null_mut(), 0);
        if bitmap.is_null() || bits.is_null() {
            return None;
        }
        let out = std::slice::from_raw_parts_mut(bits as *mut u8, picture.rgba.len());
        for (to, from) in out.as_chunks_mut::<4>().0.iter_mut().zip(picture.rgba.as_chunks::<4>().0) {
            let a = from[3] as u32;
            let by = |c: u8| ((c as u32 * a + 127) / 255) as u8;
            *to = [by(from[2]), by(from[1]), by(from[0]), from[3]];
        }
        Some(bitmap)
    }
}
