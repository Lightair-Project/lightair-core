//! The clipboard, for files: a file put there pastes into Messages, Mail, Slack or a Finder
//! window as the file itself, not its picture or its path.

use std::path::Path;

/// Puts the file at `path` on the clipboard as a file reference (macOS: a file URL on the
/// general pasteboard; Windows: `CF_HDROP`). `false` when it couldn't.
pub fn copy_file(path: &Path) -> bool {
    imp::copy_file(path)
}

/// [`copy_file`] onto a pasteboard with a name of its own (macOS): a check's, which leaves the
/// person's clipboard alone.
#[cfg(target_os = "macos")]
pub fn copy_file_to(path: &Path, board: &str) -> bool {
    imp::copy_file_to(path, Some(board))
}

#[cfg(target_os = "macos")]
mod imp {
    use std::path::Path;

    use objc2::msg_send;
    use objc2::rc::{Retained, autoreleasepool};
    use objc2::runtime::{AnyClass, AnyObject};
    use objc2_foundation::NSString;

    pub fn copy_file(path: &Path) -> bool {
        copy_file_to(path, None)
    }

    pub fn copy_file_to(path: &Path, named: Option<&str>) -> bool {
        let Some(text) = path.to_str() else { return false };
        if !path.is_file() {
            return false;
        }
        autoreleasepool(|_| unsafe {
            let (Some(board), Some(url), Some(array)) =
                (AnyClass::get(c"NSPasteboard"), AnyClass::get(c"NSURL"), AnyClass::get(c"NSArray"))
            else {
                return false;
            };
            let text = NSString::from_str(text);
            let url: Option<Retained<AnyObject>> = msg_send![url, fileURLWithPath: &*text];
            let Some(url) = url else { return false };
            let general: Option<Retained<AnyObject>> = match named {
                Some(name) => msg_send![board, pasteboardWithName: &*NSString::from_str(name)],
                None => msg_send![board, generalPasteboard],
            };
            let Some(general) = general else { return false };
            let items: Retained<AnyObject> = msg_send![array, arrayWithObject: &*url];
            let _: isize = msg_send![&*general, clearContents];
            msg_send![&*general, writeObjects: &*items]
        })
    }
}

#[cfg(windows)]
mod imp {
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;

    use windows_sys::Win32::Foundation::GlobalFree;
    use windows_sys::Win32::System::DataExchange::{CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData};
    use windows_sys::Win32::System::Memory::{GMEM_MOVEABLE, GMEM_ZEROINIT, GlobalAlloc, GlobalLock, GlobalUnlock};

    const CF_HDROP: u32 = 15;

    /// `DROPFILES` then the wide path and two terminating zeros.
    pub fn copy_file(path: &Path) -> bool {
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0, 0]).collect();
        let header = 20usize;
        let bytes = header + wide.len() * 2;
        unsafe {
            let handle = GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, bytes);
            if handle.is_null() {
                return false;
            }
            let memory = GlobalLock(handle) as *mut u8;
            if memory.is_null() {
                GlobalFree(handle);
                return false;
            }
            // pFiles = 20, fWide = 1 (the other fields zero)
            (memory as *mut u32).write_unaligned(header as u32);
            (memory.add(16) as *mut u32).write_unaligned(1);
            std::ptr::copy_nonoverlapping(wide.as_ptr() as *const u8, memory.add(header), wide.len() * 2);
            GlobalUnlock(handle);
            if OpenClipboard(std::ptr::null_mut()) == 0 {
                GlobalFree(handle);
                return false;
            }
            EmptyClipboard();
            // (the clipboard owns the memory once it's set; not set, it's still ours)
            let set = !SetClipboardData(CF_HDROP, handle).is_null();
            CloseClipboard();
            if !set {
                GlobalFree(handle);
            }
            set
        }
    }
}

#[cfg(not(any(target_os = "macos", windows)))]
mod imp {
    pub fn copy_file(_: &std::path::Path) -> bool {
        false
    }
}
