//! Thin owners of the NDK's media objects: `AMediaCodec`, `AMediaFormat` and `AImageReader`,
//! each deleted when dropped. Shared by the decoders here and lightair-encode's encoders.

use std::ffi::{CStr, CString, c_char, c_void};
use std::ptr::NonNull;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use ndk_sys as ffi;

use crate::{Error, Result};

/// `AMEDIA_OK`, or the error for `what`.
pub fn check(status: ffi::media_status_t, what: &'static str) -> Result<()> {
    if status == ffi::media_status_t::AMEDIA_OK { Ok(()) } else { Err(Error::Platform { what, status: status.0 }) }
}

/// An `AMediaFormat`.
pub struct Format(NonNull<ffi::AMediaFormat>);

unsafe impl Send for Format {}

impl Format {
    pub fn new() -> Format {
        Format(NonNull::new(unsafe { ffi::AMediaFormat_new() }).expect("AMediaFormat_new never fails"))
    }

    /// Takes over a format the NDK returned (`None` for null).
    ///
    /// # Safety
    /// `raw` must be an `AMediaFormat` the caller owns.
    pub unsafe fn from_raw(raw: *mut ffi::AMediaFormat) -> Option<Format> {
        NonNull::new(raw).map(Format)
    }

    pub fn as_ptr(&self) -> *mut ffi::AMediaFormat {
        self.0.as_ptr()
    }

    pub fn set_str(&self, key: &CStr, value: &str) {
        let v = CString::new(value).unwrap_or_default();
        unsafe { ffi::AMediaFormat_setString(self.as_ptr(), key.as_ptr(), v.as_ptr()) };
    }

    pub fn set_i32(&self, key: &CStr, value: i32) {
        unsafe { ffi::AMediaFormat_setInt32(self.as_ptr(), key.as_ptr(), value) };
    }

    pub fn set_i64(&self, key: &CStr, value: i64) {
        unsafe { ffi::AMediaFormat_setInt64(self.as_ptr(), key.as_ptr(), value) };
    }

    pub fn set_f32(&self, key: &CStr, value: f32) {
        unsafe { ffi::AMediaFormat_setFloat(self.as_ptr(), key.as_ptr(), value) };
    }

    pub fn set_buffer(&self, key: &CStr, data: &[u8]) {
        unsafe { ffi::AMediaFormat_setBuffer(self.as_ptr(), key.as_ptr(), data.as_ptr().cast(), data.len()) };
    }

    pub fn i32(&self, key: &CStr) -> Option<i32> {
        let mut v = 0;
        unsafe { ffi::AMediaFormat_getInt32(self.as_ptr(), key.as_ptr(), &mut v) }.then_some(v)
    }

    pub fn string(&self, key: &CStr) -> Option<String> {
        let mut out: *const c_char = std::ptr::null();
        if !unsafe { ffi::AMediaFormat_getString(self.as_ptr(), key.as_ptr(), &mut out) } || out.is_null() {
            return None;
        }
        Some(unsafe { CStr::from_ptr(out) }.to_string_lossy().into_owned())
    }

    /// A byte buffer the format holds (`csd-0`), copied.
    pub fn buffer(&self, key: &CStr) -> Option<Vec<u8>> {
        let mut data: *mut c_void = std::ptr::null_mut();
        let mut size = 0usize;
        if !unsafe { ffi::AMediaFormat_getBuffer(self.as_ptr(), key.as_ptr(), &mut data, &mut size) } || data.is_null()
        {
            return None;
        }
        Some(unsafe { std::slice::from_raw_parts(data.cast::<u8>(), size) }.to_vec())
    }
}

impl Default for Format {
    fn default() -> Format {
        Format::new()
    }
}

impl std::fmt::Debug for Format {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = unsafe { ffi::AMediaFormat_toString(self.as_ptr()) };
        if s.is_null() {
            return write!(f, "AMediaFormat");
        }
        write!(f, "{}", unsafe { CStr::from_ptr(s) }.to_string_lossy())
    }
}

impl Drop for Format {
    fn drop(&mut self) {
        unsafe { ffi::AMediaFormat_delete(self.as_ptr()) };
    }
}

/// What `dequeueOutputBuffer` gave.
#[derive(Debug, Clone, Copy)]
pub enum Output {
    /// A buffer: its index, where its data is, its time (µs) and flags.
    Buffer { index: usize, offset: usize, size: usize, time_us: i64, flags: u32 },
    /// The output format changed ([`Codec::output_format`]).
    FormatChanged,
    /// Nothing ready yet.
    TryAgain,
}

/// The `BUFFER_FLAG_*` values.
pub const FLAG_KEY_FRAME: u32 = 1;
pub const FLAG_CODEC_CONFIG: u32 = 2;
pub const FLAG_END_OF_STREAM: u32 = 4;

/// An `AMediaCodec`, stopped and deleted when dropped.
pub struct Codec {
    raw: NonNull<ffi::AMediaCodec>,
    started: bool,
}

// MediaCodec's synchronous calls may come from any thread, one at a time (the owner's `&mut`).
unsafe impl Send for Codec {}
unsafe impl Sync for Codec {}

impl Codec {
    /// The system's decoder for `mime`, `None` when it has none.
    pub fn decoder(mime: &str) -> Option<Codec> {
        let m = CString::new(mime).ok()?;
        NonNull::new(unsafe { ffi::AMediaCodec_createDecoderByType(m.as_ptr()) })
            .map(|raw| Codec { raw, started: false })
    }

    /// The system's encoder for `mime`, `None` when it has none.
    pub fn encoder(mime: &str) -> Option<Codec> {
        let m = CString::new(mime).ok()?;
        NonNull::new(unsafe { ffi::AMediaCodec_createEncoderByType(m.as_ptr()) })
            .map(|raw| Codec { raw, started: false })
    }

    pub fn as_ptr(&self) -> *mut ffi::AMediaCodec {
        self.raw.as_ptr()
    }

    /// The component's name (`c2.exynos.h264.decoder`).
    pub fn name(&self) -> String {
        let mut out: *mut c_char = std::ptr::null_mut();
        if unsafe { ffi::AMediaCodec_getName(self.as_ptr(), &mut out) } != ffi::media_status_t::AMEDIA_OK
            || out.is_null()
        {
            return "MediaCodec".into();
        }
        let s = unsafe { CStr::from_ptr(out) }.to_string_lossy().into_owned();
        unsafe { ffi::AMediaCodec_releaseName(self.as_ptr(), out) };
        s
    }

    /// Configures it: `window` is the decoder's output surface or null; `encode` for an encoder.
    ///
    /// # Safety
    /// `window` must be null or a valid `ANativeWindow`.
    pub unsafe fn configure(&self, format: &Format, window: *mut ffi::ANativeWindow, encode: bool) -> Result<()> {
        let flags = if encode { ffi::AMEDIACODEC_CONFIGURE_FLAG_ENCODE as u32 } else { 0 };
        check(
            unsafe { ffi::AMediaCodec_configure(self.as_ptr(), format.as_ptr(), window, std::ptr::null_mut(), flags) },
            "the codec refused its format",
        )
    }

    /// An encoder's input surface (after `configure`, before `start`), one reference the caller's.
    pub fn create_input_surface(&self) -> Result<NonNull<ffi::ANativeWindow>> {
        let mut w: *mut ffi::ANativeWindow = std::ptr::null_mut();
        check(unsafe { ffi::AMediaCodec_createInputSurface(self.as_ptr(), &mut w) }, "no input surface")?;
        NonNull::new(w).ok_or(Error::Platform { what: "no input surface", status: -1 })
    }

    pub fn start(&mut self) -> Result<()> {
        check(unsafe { ffi::AMediaCodec_start(self.as_ptr()) }, "the codec didn't start")?;
        self.started = true;
        Ok(())
    }

    /// Drops every buffer in and out (a seek); the codec carries on.
    pub fn flush(&self) -> Result<()> {
        check(unsafe { ffi::AMediaCodec_flush(self.as_ptr()) }, "the codec couldn't be flushed")
    }

    pub fn set_parameters(&self, format: &Format) {
        unsafe { ffi::AMediaCodec_setParameters(self.as_ptr(), format.as_ptr()) };
    }

    pub fn signal_end_of_input(&self) -> Result<()> {
        check(unsafe { ffi::AMediaCodec_signalEndOfInputStream(self.as_ptr()) }, "the encoder's input didn't end")
    }

    /// The next free input buffer's index, waiting up to `timeout_us`.
    pub fn dequeue_input(&self, timeout_us: i64) -> Option<usize> {
        let i = unsafe { ffi::AMediaCodec_dequeueInputBuffer(self.as_ptr(), timeout_us) };
        (i >= 0).then_some(i as usize)
    }

    /// An input buffer's memory.
    #[allow(clippy::mut_from_ref)] // the codec lends each buffer to one caller until it's queued
    pub fn input_buffer(&self, index: usize) -> &mut [u8] {
        let mut size = 0usize;
        let p = unsafe { ffi::AMediaCodec_getInputBuffer(self.as_ptr(), index, &mut size) };
        if p.is_null() {
            return &mut [];
        }
        unsafe { std::slice::from_raw_parts_mut(p, size) }
    }

    pub fn queue_input(&self, index: usize, size: usize, time_us: u64, flags: u32) -> Result<()> {
        check(
            unsafe { ffi::AMediaCodec_queueInputBuffer(self.as_ptr(), index, 0, size, time_us, flags) },
            "a buffer couldn't be given to the codec",
        )
    }

    /// The next output, waiting up to `timeout_us`.
    pub fn dequeue_output(&self, timeout_us: i64) -> Output {
        let mut info = ffi::AMediaCodecBufferInfo { offset: 0, size: 0, presentationTimeUs: 0, flags: 0 };
        let i = unsafe { ffi::AMediaCodec_dequeueOutputBuffer(self.as_ptr(), &mut info, timeout_us) };
        if i >= 0 {
            return Output::Buffer {
                index: i as usize,
                offset: info.offset.max(0) as usize,
                size: info.size.max(0) as usize,
                time_us: info.presentationTimeUs,
                flags: info.flags,
            };
        }
        if i == ffi::AMEDIACODEC_INFO_OUTPUT_FORMAT_CHANGED as isize {
            Output::FormatChanged
        } else {
            // TRY_AGAIN_LATER, OUTPUT_BUFFERS_CHANGED (nothing to do with the NDK's buffers)
            Output::TryAgain
        }
    }

    /// An output buffer's memory (a codec writing into memory, not a surface).
    pub fn output_buffer(&self, index: usize) -> &[u8] {
        let mut size = 0usize;
        let p = unsafe { ffi::AMediaCodec_getOutputBuffer(self.as_ptr(), index, &mut size) };
        if p.is_null() {
            return &[];
        }
        unsafe { std::slice::from_raw_parts(p, size) }
    }

    /// Gives an output buffer back; `render`: to the output surface first.
    pub fn release_output(&self, index: usize, render: bool) {
        unsafe { ffi::AMediaCodec_releaseOutputBuffer(self.as_ptr(), index, render) };
    }

    /// The input's format once configured (an encoder taking buffers: their `stride` and
    /// `slice-height`).
    pub fn input_format(&self) -> Option<Format> {
        unsafe { Format::from_raw(ffi::AMediaCodec_getInputFormat(self.as_ptr())) }
    }

    pub fn output_format(&self) -> Option<Format> {
        unsafe { Format::from_raw(ffi::AMediaCodec_getOutputFormat(self.as_ptr())) }
    }
}

impl Drop for Codec {
    fn drop(&mut self) {
        unsafe {
            if self.started {
                ffi::AMediaCodec_stop(self.as_ptr());
            }
            ffi::AMediaCodec_delete(self.as_ptr());
        }
    }
}

/// Counts images as they arrive, for a waiting decoder.
#[derive(Default)]
struct Arrivals {
    count: Mutex<u64>,
    cond: Condvar,
}

unsafe extern "C" fn on_image(context: *mut c_void, _reader: *mut ffi::AImageReader) {
    let a = unsafe { &*(context as *const Arrivals) };
    *a.count.lock().unwrap_or_else(|e| e.into_inner()) += 1;
    a.cond.notify_all();
}

/// An `AImageReader`: a decoder's output surface whose images are taken one at a time. Deleted
/// when the decoder and every image taken from it are gone (images keep it with an `Arc`).
pub struct ImageReader {
    raw: NonNull<ffi::AImageReader>,
    window: *mut ffi::ANativeWindow,
    /// Lives as long as the reader (its listener's context).
    arrivals: Box<Arrivals>,
}

unsafe impl Send for ImageReader {}
unsafe impl Sync for ImageReader {}

impl ImageReader {
    /// A reader of `max_images` images of `size`, in `format` (an `AIMAGE_FORMAT_*`) with `usage`
    /// (`AHARDWAREBUFFER_USAGE_*`).
    pub fn new(size: (u32, u32), format: i32, usage: u64, max_images: i32) -> Result<Arc<ImageReader>> {
        let mut raw: *mut ffi::AImageReader = std::ptr::null_mut();
        check(
            unsafe {
                ffi::AImageReader_newWithUsage(size.0 as i32, size.1 as i32, format, usage, max_images, &mut raw)
            },
            "no image reader",
        )?;
        let raw = NonNull::new(raw).ok_or(Error::Platform { what: "no image reader", status: -1 })?;
        let arrivals = Box::new(Arrivals::default());
        let mut listener = ffi::AImageReader_ImageListener {
            context: (&*arrivals as *const Arrivals).cast_mut().cast(),
            onImageAvailable: Some(on_image),
        };
        let mut window: *mut ffi::ANativeWindow = std::ptr::null_mut();
        unsafe {
            ffi::AImageReader_setImageListener(raw.as_ptr(), &mut listener);
            ffi::AImageReader_getWindow(raw.as_ptr(), &mut window);
        }
        if window.is_null() {
            unsafe { ffi::AImageReader_delete(raw.as_ptr()) };
            return Err(Error::Platform { what: "the image reader has no surface", status: -1 });
        }
        Ok(Arc::new(ImageReader { raw, window, arrivals }))
    }

    /// Its surface (owned by the reader: no reference given).
    pub fn window(&self) -> *mut ffi::ANativeWindow {
        self.window
    }

    /// The next image, waiting up to `wait` for one to arrive.
    pub fn next(&self, wait: Duration) -> Option<NonNull<ffi::AImage>> {
        let deadline = std::time::Instant::now() + wait;
        loop {
            let seen = *self.arrivals.count.lock().unwrap_or_else(|e| e.into_inner());
            let mut image: *mut ffi::AImage = std::ptr::null_mut();
            let status = unsafe { ffi::AImageReader_acquireNextImage(self.raw.as_ptr(), &mut image) };
            if status == ffi::media_status_t::AMEDIA_OK
                && let Some(i) = NonNull::new(image)
            {
                return Some(i);
            }
            if status == ffi::media_status_t::AMEDIA_IMGREADER_MAX_IMAGES_ACQUIRED {
                tracing::debug!("every decoded picture is held: waiting for one to be given back");
            } else if status != ffi::media_status_t::AMEDIA_IMGREADER_NO_BUFFER_AVAILABLE {
                tracing::trace!(status = status.0, "no image");
            }
            let now = std::time::Instant::now();
            if now >= deadline {
                return None;
            }
            let count = self.arrivals.count.lock().unwrap_or_else(|e| e.into_inner());
            let left = deadline - now;
            // held images coming back don't signal: look again every few milliseconds
            let _ = self.arrivals.cond.wait_timeout_while(count, left.min(Duration::from_millis(4)), |c| *c == seen);
        }
    }

    /// Every image waiting, thrown away (after a seek).
    pub fn discard_all(&self) {
        loop {
            let mut image: *mut ffi::AImage = std::ptr::null_mut();
            let status = unsafe { ffi::AImageReader_acquireNextImage(self.raw.as_ptr(), &mut image) };
            if status != ffi::media_status_t::AMEDIA_OK || image.is_null() {
                return;
            }
            unsafe { ffi::AImage_delete(image) };
        }
    }
}

impl Drop for ImageReader {
    fn drop(&mut self) {
        unsafe {
            ffi::AImageReader_setImageListener(self.raw.as_ptr(), std::ptr::null_mut());
            ffi::AImageReader_delete(self.raw.as_ptr());
        }
    }
}
