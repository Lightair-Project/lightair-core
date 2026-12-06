//! A decoded picture as Android's decoder wrote it: an `AImage` from the decoder's image reader
//! and its `AHardwareBuffer`, handed on without copying and given back to the reader when the last
//! clone drops.

use std::fmt;
use std::ptr::NonNull;
use std::sync::Arc;

use ndk_sys as ffi;

use super::ndk::ImageReader;

struct Held {
    image: NonNull<ffi::AImage>,
    buffer: NonNull<ffi::AHardwareBuffer>,
    /// The buffer's own size (often larger than the picture: codecs align it).
    size: (u32, u32),
    /// The picture inside it: left, top, width, height.
    crop: (u32, u32, u32, u32),
    /// The image's timestamp (ns), as the decoder released it.
    timestamp: i64,
    /// The reader stays until its last image is given back.
    _reader: Arc<ImageReader>,
}

// AImage_delete takes the reader's lock; the buffer isn't written while the image is held.
unsafe impl Send for Held {}
unsafe impl Sync for Held {}

impl Drop for Held {
    fn drop(&mut self) {
        unsafe { ffi::AImage_delete(self.image.as_ptr()) };
    }
}

/// A decoded picture in an `AHardwareBuffer` the GPU can sample (imported into Vulkan with
/// a Y′CbCr conversion by lightair-render).
#[derive(Clone)]
pub struct HardwareBufferRef(Arc<Held>);

impl fmt::Debug for HardwareBufferRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (w, h) = self.0.size;
        let (x, y, cw, ch) = self.0.crop;
        write!(f, "HardwareBufferRef({w}×{h}, picture {cw}×{ch} at {x},{y})")
    }
}

impl HardwareBufferRef {
    /// Takes over `image` (deleted with the last clone), `None` when it has no hardware buffer.
    pub(crate) fn new(image: NonNull<ffi::AImage>, reader: Arc<ImageReader>) -> Option<HardwareBufferRef> {
        let mut buffer: *mut ffi::AHardwareBuffer = std::ptr::null_mut();
        let status = unsafe { ffi::AImage_getHardwareBuffer(image.as_ptr(), &mut buffer) };
        let Some(buffer) = NonNull::new(buffer).filter(|_| status == ffi::media_status_t::AMEDIA_OK) else {
            unsafe { ffi::AImage_delete(image.as_ptr()) };
            return None;
        };
        let mut desc = ffi::AHardwareBuffer_Desc {
            width: 0,
            height: 0,
            layers: 0,
            format: 0,
            usage: 0,
            stride: 0,
            rfu0: 0,
            rfu1: 0,
        };
        unsafe { ffi::AHardwareBuffer_describe(buffer.as_ptr(), &mut desc) };
        let mut rect = ffi::AImageCropRect { left: 0, top: 0, right: 0, bottom: 0 };
        let crop = if unsafe { ffi::AImage_getCropRect(image.as_ptr(), &mut rect) } == ffi::media_status_t::AMEDIA_OK
            && rect.right > rect.left
            && rect.bottom > rect.top
        {
            let r = |v: i32, max: u32| (v.max(0) as u32).min(max);
            let (l, t) = (r(rect.left, desc.width), r(rect.top, desc.height));
            (l, t, r(rect.right, desc.width) - l, r(rect.bottom, desc.height) - t)
        } else {
            (0, 0, desc.width, desc.height)
        };
        let mut timestamp = 0i64;
        unsafe { ffi::AImage_getTimestamp(image.as_ptr(), &mut timestamp) };
        Some(HardwareBufferRef(Arc::new(Held {
            image,
            buffer,
            size: (desc.width, desc.height),
            crop,
            timestamp,
            _reader: reader,
        })))
    }

    /// The `AHardwareBuffer` (borrowed: valid while this or a clone lives).
    pub fn buffer(&self) -> *mut ffi::AHardwareBuffer {
        self.0.buffer.as_ptr()
    }

    /// The buffer's own size in pixels.
    pub fn buffer_size(&self) -> (u32, u32) {
        self.0.size
    }

    /// The picture inside the buffer: left, top, width, height.
    pub fn crop(&self) -> (u32, u32, u32, u32) {
        self.0.crop
    }

    /// The picture's size.
    pub fn size(&self) -> (u32, u32) {
        (self.0.crop.2, self.0.crop.3)
    }

    /// The image's timestamp in nanoseconds, as the decoder gave it.
    pub fn timestamp(&self) -> i64 {
        self.0.timestamp
    }
}
