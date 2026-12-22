//! No overlays here.

use super::{Display, Frame, Options, Window};

#[derive(Clone)]
pub struct Handle;

impl Handle {
    pub unsafe fn new(_: *mut std::ffi::c_void) -> Option<Handle> {
        None
    }
}

pub struct Overlay;

impl Overlay {
    pub fn new(_: &Handle, _: Options) -> Option<Overlay> {
        None
    }
    pub fn uncaptured(&self) -> bool {
        false
    }
    pub fn set_click_through(&self, _: bool) {}
    pub fn place(&self, _: Frame) {}
    pub fn show(&self) {}
    pub fn hide(&self) {}
    pub fn focus(&self) {}
}

pub fn displays() -> Vec<Display> {
    Vec::new()
}

#[derive(Default)]
pub struct WindowFinder;

impl WindowFinder {
    pub fn at(&mut self, _: f64, _: f64) -> Option<Window> {
        None
    }
}
