//! The GPU behind a Direct3D 11 device (maker, model, its place among the adapters), the
//! makers' runtime libraries loaded by name at run time (no link-time dependency, so Lightair
//! starts on any PC), and where Intel's driver keeps its oneVPL runtime.

use std::ffi::c_void;

use windows::Win32::Devices::DeviceAndDriverInstallation::{
    CM_GETIDLIST_FILTER_CLASS, CM_GETIDLIST_FILTER_PRESENT, CM_Get_Device_ID_List_SizeW, CM_Get_Device_ID_ListW,
    CM_LOCATE_DEVNODE_NORMAL, CM_Locate_DevNodeW, CM_Open_DevNode_Key, CM_REGISTRY_SOFTWARE, CR_SUCCESS,
    RegDisposition_OpenExisting,
};
use windows::Win32::Foundation::{ERROR_SUCCESS, HMODULE};
use windows::Win32::Graphics::Direct3D11::ID3D11Device;
use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIDevice, IDXGIFactory1};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::Win32::System::Registry::{HKEY, KEY_READ, RegCloseKey, RegQueryValueExW};
use windows::core::{Interface, PCSTR, PCWSTR};

/// One GPU, as DXGI describes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Adapter {
    /// PCI vendor ID (0x10DE NVIDIA, 0x1002 AMD, 0x8086 Intel).
    pub vendor_id: u32,
    pub device_id: u32,
    /// What the driver calls it ("NVIDIA GeForce RTX 4070").
    pub name: String,
    /// Its place in DXGI's list of adapters (oneVPL's implementation number for it).
    pub index: u32,
}

impl Adapter {
    /// The GPU `device` runs on.
    pub(crate) fn of(device: &ID3D11Device) -> Option<Adapter> {
        let dxgi: IDXGIDevice = device.cast().ok()?;
        let adapter = unsafe { dxgi.GetAdapter() }.ok()?;
        let desc = unsafe { adapter.GetDesc() }.ok()?;
        let len = desc.Description.iter().position(|&c| c == 0).unwrap_or(desc.Description.len());
        let name = String::from_utf16_lossy(&desc.Description[..len]);
        let luid = desc.AdapterLuid;
        // its index among the adapters, by LUID
        let mut index = 0;
        if let Ok(factory) = unsafe { CreateDXGIFactory1::<IDXGIFactory1>() } {
            let mut i = 0;
            while let Ok(a) = unsafe { factory.EnumAdapters1(i) } {
                if let Ok(d) = unsafe { a.GetDesc1() }
                    && d.AdapterLuid.LowPart == luid.LowPart
                    && d.AdapterLuid.HighPart == luid.HighPart
                {
                    index = i;
                    break;
                }
                i += 1;
            }
        }
        Some(Adapter { vendor_id: desc.VendorId, device_id: desc.DeviceId, name, index })
    }
}

/// A runtime library loaded for the life of the process (the makers' runtimes are never
/// unloaded: a driver's threads may still run in them).
#[derive(Debug, Clone, Copy)]
pub(crate) struct Library(HMODULE);

// A module handle is a plain address, valid on every thread.
unsafe impl Send for Library {}
unsafe impl Sync for Library {}

impl Library {
    /// Loads `path` (a name alone: the system's search order).
    pub(crate) fn load(path: &str) -> Option<Library> {
        let wide: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();
        unsafe { LoadLibraryW(PCWSTR(wide.as_ptr())) }.ok().map(Library)
    }

    /// The address of the exported function `name` (a NUL-terminated name).
    pub(crate) fn symbol(&self, name: &[u8]) -> Option<*const c_void> {
        debug_assert_eq!(name.last(), Some(&0));
        unsafe { GetProcAddress(self.0, PCSTR(name.as_ptr())) }.map(|f| f as *const c_void)
    }
}

/// Where Intel's driver keeps its oneVPL GPU runtime for the GPU with PCI device ID
/// `device_id` (the folder in the driver store, from the display adapter's software key).
pub(crate) fn intel_runtime_folder(device_id: u32) -> Option<String> {
    // the display adapters class
    let class: Vec<u16> = "{4d36e968-e325-11ce-bfc1-08002be10318}".encode_utf16().chain(std::iter::once(0)).collect();
    let flags = CM_GETIDLIST_FILTER_CLASS | CM_GETIDLIST_FILTER_PRESENT;
    let mut list = Vec::new();
    for _ in 0..4 {
        let mut len = 0u32;
        if unsafe { CM_Get_Device_ID_List_SizeW(&mut len, PCWSTR(class.as_ptr()), flags) } != CR_SUCCESS || len == 0 {
            return None;
        }
        list = vec![0u16; len as usize];
        if unsafe { CM_Get_Device_ID_ListW(PCWSTR(class.as_ptr()), &mut list, flags) } == CR_SUCCESS {
            break;
        }
        list.clear();
    }
    let wanted = format!("DEV_{device_id:04X}");
    for id in list.split(|&c| c == 0).filter(|s| !s.is_empty()) {
        let text = String::from_utf16_lossy(id).to_ascii_uppercase();
        if !text.contains("VEN_8086") || !text.contains(&wanted) {
            continue;
        }
        let mut node_id: Vec<u16> = id.to_vec();
        node_id.push(0);
        let mut node = 0u32;
        if unsafe { CM_Locate_DevNodeW(&mut node, PCWSTR(node_id.as_ptr()), CM_LOCATE_DEVNODE_NORMAL) } != CR_SUCCESS {
            continue;
        }
        let mut key = HKEY::default();
        if unsafe {
            CM_Open_DevNode_Key(node, KEY_READ.0, 0, RegDisposition_OpenExisting, &mut key, CM_REGISTRY_SOFTWARE)
        } != CR_SUCCESS
        {
            continue;
        }
        let value: Vec<u16> = "DriverStorePathForVPL".encode_utf16().chain(std::iter::once(0)).collect();
        let mut buffer = vec![0u16; 1024];
        let mut bytes = (buffer.len() * 2) as u32;
        let status = unsafe {
            RegQueryValueExW(
                key,
                PCWSTR(value.as_ptr()),
                None,
                None,
                Some(buffer.as_mut_ptr() as *mut u8),
                Some(&mut bytes),
            )
        };
        let _ = unsafe { RegCloseKey(key) };
        if status != ERROR_SUCCESS {
            continue;
        }
        let len = buffer.iter().position(|&c| c == 0).unwrap_or((bytes / 2) as usize);
        let mut path = String::from_utf16_lossy(&buffer[..len]);
        if path.is_empty() {
            continue;
        }
        if !path.ends_with('\\') && !path.ends_with('/') {
            path.push('\\');
        }
        return Some(path);
    }
    None
}
