//! What Apple's Vision finds in a picture (macOS): faces, people and the most eye-catching
//! area, each as boxes (x, y, w, h: fractions from the top left). Used to find what an
//! auto-reframe follows; elsewhere, and where Vision finds nothing, `reframe` studies motion
//! and contrast itself.

use std::ffi::c_void;
use std::sync::{Condvar, Mutex, PoisonError};

use objc2::rc::autoreleasepool;
use objc2::runtime::{AnyClass, AnyObject};
use objc2::{Encode, Encoding, RefEncode, msg_send};

/// Whether a person segmentation is running, anywhere in the process.
static SEGMENTING: Mutex<bool> = Mutex::new(false);
static SEGMENTED: Condvar = Condvar::new();

/// Waits for the process's turn to run a person segmentation. Vision sets up shared state as such
/// a request runs, and two at once (two cameras with a background, or one starting while another
/// runs) crash inside it, so every one, here and in any other library of the app, runs between
/// this and [`segmentation_unlock`]. A pair of functions, rather than a guard, so the app can hand
/// them to code in another language.
pub extern "C" fn segmentation_lock() {
    let mut running = SEGMENTING.lock().unwrap_or_else(PoisonError::into_inner);
    while *running {
        running = SEGMENTED.wait(running).unwrap_or_else(PoisonError::into_inner);
    }
    *running = true;
}

/// Ends the turn [`segmentation_lock`] waited for.
pub extern "C" fn segmentation_unlock() {
    *SEGMENTING.lock().unwrap_or_else(PoisonError::into_inner) = false;
    SEGMENTED.notify_one();
}

/// [`segmentation_lock`] held until it's dropped.
struct Segmenting;

impl Segmenting {
    fn start() -> Segmenting {
        segmentation_lock();
        Segmenting
    }
}

impl Drop for Segmenting {
    fn drop(&mut self) {
        segmentation_unlock();
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct CGPoint {
    x: f64,
    y: f64,
}
// SAFETY: CGPoint's Objective-C encoding.
unsafe impl Encode for CGPoint {
    const ENCODING: Encoding = Encoding::Struct("CGPoint", &[f64::ENCODING, f64::ENCODING]);
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct CGSize {
    width: f64,
    height: f64,
}
// SAFETY: CGSize's Objective-C encoding.
unsafe impl Encode for CGSize {
    const ENCODING: Encoding = Encoding::Struct("CGSize", &[f64::ENCODING, f64::ENCODING]);
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct CGRect {
    origin: CGPoint,
    size: CGSize,
}
// SAFETY: CGRect's Objective-C encoding.
unsafe impl Encode for CGRect {
    const ENCODING: Encoding = Encoding::Struct("CGRect", &[CGPoint::ENCODING, CGSize::ENCODING]);
}

/// A `CVPixelBufferRef`'s target.
#[repr(C)]
struct CVBuffer {
    _p: [u8; 0],
}
// SAFETY: CVPixelBufferRef's Objective-C encoding (^{__CVBuffer=}).
unsafe impl RefEncode for CVBuffer {
    const ENCODING_REF: Encoding = Encoding::Pointer(&Encoding::Struct("__CVBuffer", &[]));
}

#[link(name = "Vision", kind = "framework")]
unsafe extern "C" {}

#[link(name = "CoreVideo", kind = "framework")]
unsafe extern "C" {
    fn CVPixelBufferCreateWithBytes(
        allocator: *const c_void,
        width: usize,
        height: usize,
        format: u32,
        base: *mut c_void,
        bytes_per_row: usize,
        release: *const c_void,
        release_ref: *mut c_void,
        attributes: *const c_void,
        out: *mut *mut CVBuffer,
    ) -> i32;
    fn CVPixelBufferRelease(buffer: *mut CVBuffer);
    fn CVPixelBufferLockBaseAddress(buffer: *mut CVBuffer, flags: u64) -> i32;
    fn CVPixelBufferUnlockBaseAddress(buffer: *mut CVBuffer, flags: u64) -> i32;
    fn CVPixelBufferGetBaseAddress(buffer: *mut CVBuffer) -> *const u8;
    fn CVPixelBufferGetBytesPerRow(buffer: *mut CVBuffer) -> usize;
    fn CVPixelBufferGetWidth(buffer: *mut CVBuffer) -> usize;
    fn CVPixelBufferGetHeight(buffer: *mut CVBuffer) -> usize;
    fn CVPixelBufferGetPixelFormatType(buffer: *mut CVBuffer) -> u32;
}

/// kCVPixelFormatType_32BGRA.
const BGRA: u32 = u32::from_be_bytes(*b"BGRA");

/// What to look for.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Find {
    Faces,
    People,
    /// The area that draws the eye (attention-based saliency).
    Salient,
}

/// The boxes of `find` in an RGBA picture (largest first).
pub fn boxes(rgba: &[u8], width: usize, height: usize, find: Find) -> Vec<[f32; 4]> {
    if width == 0 || height == 0 || rgba.len() < width * height * 4 {
        return Vec::new();
    }
    // Vision wants BGRA
    let mut bgra = rgba[..width * height * 4].to_vec();
    for p in bgra.as_chunks_mut::<4>().0 {
        p.swap(0, 2);
    }
    boxes_bgra(&mut bgra, width, height, width * 4, find)
}

/// The boxes of `find` in a BGRA picture whose rows are `stride` bytes apart (largest first):
/// (x, y, width, height) each, 0..1 from its top left. Also the live Face blur's finder
/// (`lightair-host`'s `vision::faces`), on the small copy its filters make.
pub fn boxes_bgra(bgra: &mut [u8], width: usize, height: usize, stride: usize, find: Find) -> Vec<[f32; 4]> {
    find_bgra(bgra, width, height, stride, find).unwrap_or_default()
}

/// [`boxes_bgra`], or `None` when Vision couldn't look (none found is an empty list).
pub fn find_bgra(bgra: &mut [u8], width: usize, height: usize, stride: usize, find: Find) -> Option<Vec<[f32; 4]>> {
    if width == 0 || height == 0 || stride < width * 4 || bgra.len() < stride * height {
        return None;
    }
    let class = match find {
        Find::Faces => c"VNDetectFaceRectanglesRequest",
        Find::People => c"VNDetectHumanRectanglesRequest",
        Find::Salient => c"VNGenerateAttentionBasedSaliencyImageRequest",
    };
    let (Some(request_class), Some(handler_class), Some(array_class), Some(dict_class)) = (
        AnyClass::get(class),
        AnyClass::get(c"VNImageRequestHandler"),
        AnyClass::get(c"NSArray"),
        AnyClass::get(c"NSDictionary"),
    ) else {
        return None;
    };
    let mut pb: *mut CVBuffer = std::ptr::null_mut();
    let made = unsafe {
        CVPixelBufferCreateWithBytes(
            std::ptr::null(),
            width,
            height,
            BGRA,
            bgra.as_mut_ptr() as *mut c_void,
            stride,
            std::ptr::null(),
            std::ptr::null_mut(),
            std::ptr::null(),
            &mut pb,
        )
    };
    if made != 0 || pb.is_null() {
        return None;
    }
    let mut looked = false;
    let mut out = autoreleasepool(|_| unsafe {
        let request: *mut AnyObject = msg_send![request_class, new];
        let options: *mut AnyObject = msg_send![dict_class, dictionary];
        let handler: *mut AnyObject = msg_send![handler_class, alloc];
        let handler: *mut AnyObject = msg_send![handler, initWithCVPixelBuffer: pb, options: options];
        let mut found: Vec<[f32; 4]> = Vec::new();
        if !request.is_null() && !handler.is_null() {
            let requests: *mut AnyObject = msg_send![array_class, arrayWithObject: request];
            let mut error: *mut AnyObject = std::ptr::null_mut();
            let ok: bool = msg_send![handler, performRequests: requests, error: &mut error];
            looked = ok;
            if ok {
                let results: *mut AnyObject = msg_send![request, results];
                let n: usize = if results.is_null() { 0 } else { msg_send![results, count] };
                let mut take = |obs: *mut AnyObject| {
                    let r: CGRect = msg_send![obs, boundingBox];
                    // Vision's origin is the bottom left
                    let (x, w, h) = (r.origin.x as f32, r.size.width as f32, r.size.height as f32);
                    found.push([x, 1.0 - r.origin.y as f32 - h, w, h]);
                };
                for i in 0..n.min(if find == Find::Faces { 64 } else { 16 }) {
                    let obs: *mut AnyObject = msg_send![results, objectAtIndex: i];
                    if find == Find::Salient {
                        let objects: *mut AnyObject = msg_send![obs, salientObjects];
                        let m: usize = if objects.is_null() { 0 } else { msg_send![objects, count] };
                        for j in 0..m.min(8) {
                            let o: *mut AnyObject = msg_send![objects, objectAtIndex: j];
                            take(o);
                        }
                    } else {
                        take(obs);
                    }
                }
            }
        }
        if !handler.is_null() {
            let _: () = msg_send![handler, release];
        }
        if !request.is_null() {
            let _: () = msg_send![request, release];
        }
        found
    });
    unsafe { CVPixelBufferRelease(pb) };
    out.sort_by(|a, b| (b[2] * b[3]).total_cmp(&(a[2] * a[3])));
    looked.then_some(out)
}

/// kCVPixelFormatType_OneComponent8.
const ONE_COMPONENT_8: u32 = u32::from_be_bytes(*b"L008");

/// How carefully Vision finds the person ([`person_matte`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Care {
    /// The finest edges (hair), slowest: a clip studied once.
    Accurate,
    /// Quicker, a little coarser: a frame found while it's drawn.
    Balanced,
}

/// Where the person is in an RGBA picture: Apple's person segmentation, one byte of coverage a
/// pixel (255 the person), row by row, with its size (Vision's own). `None` when Vision can't
/// say.
pub fn person_matte(rgba: &[u8], width: usize, height: usize, care: Care) -> Option<(Vec<u8>, usize, usize)> {
    if width == 0 || height == 0 || rgba.len() < width * height * 4 {
        return None;
    }
    let (request_class, handler_class, array_class, dict_class) = (
        AnyClass::get(c"VNGeneratePersonSegmentationRequest")?,
        AnyClass::get(c"VNImageRequestHandler")?,
        AnyClass::get(c"NSArray")?,
        AnyClass::get(c"NSDictionary")?,
    );
    // Vision wants BGRA; the segmentation works at its own size, so a copy of at most 1024 wide
    let k = (1024.0 / width as f32).min(1.0);
    let (w, h) = (((width as f32 * k) as usize).max(1), ((height as f32 * k) as usize).max(1));
    let mut bgra = vec![0u8; w * h * 4];
    for y in 0..h {
        let sy = (y * height / h).min(height - 1);
        for x in 0..w {
            let sx = (x * width / w).min(width - 1);
            let s = (sy * width + sx) * 4;
            let d = (y * w + x) * 4;
            bgra[d] = rgba[s + 2];
            bgra[d + 1] = rgba[s + 1];
            bgra[d + 2] = rgba[s];
            bgra[d + 3] = 255;
        }
    }
    let mut pb: *mut CVBuffer = std::ptr::null_mut();
    let made = unsafe {
        CVPixelBufferCreateWithBytes(
            std::ptr::null(),
            w,
            h,
            BGRA,
            bgra.as_mut_ptr() as *mut c_void,
            w * 4,
            std::ptr::null(),
            std::ptr::null_mut(),
            std::ptr::null(),
            &mut pb,
        )
    };
    if made != 0 || pb.is_null() {
        return None;
    }
    let out = autoreleasepool(|_| unsafe {
        let request: *mut AnyObject = msg_send![request_class, new];
        let options: *mut AnyObject = msg_send![dict_class, dictionary];
        let handler: *mut AnyObject = msg_send![handler_class, alloc];
        let handler: *mut AnyObject = msg_send![handler, initWithCVPixelBuffer: pb, options: options];
        let mut found = None;
        if !request.is_null() && !handler.is_null() {
            // (VNGeneratePersonSegmentationRequestQualityLevelAccurate 0, Balanced 1, Fast 2)
            let level: usize = match care {
                Care::Accurate => 0,
                Care::Balanced => 1,
            };
            let _: () = msg_send![request, setQualityLevel: level];
            let requests: *mut AnyObject = msg_send![array_class, arrayWithObject: request];
            let mut error: *mut AnyObject = std::ptr::null_mut();
            let ok: bool = {
                let _turn = Segmenting::start();
                msg_send![handler, performRequests: requests, error: &mut error]
            };
            if ok {
                let results: *mut AnyObject = msg_send![request, results];
                let n: usize = if results.is_null() { 0 } else { msg_send![results, count] };
                if n > 0 {
                    let obs: *mut AnyObject = msg_send![results, objectAtIndex: 0usize];
                    let buffer: *mut CVBuffer = msg_send![obs, pixelBuffer];
                    if !buffer.is_null()
                        && CVPixelBufferGetPixelFormatType(buffer) == ONE_COMPONENT_8
                        && CVPixelBufferLockBaseAddress(buffer, 1) == 0
                    {
                        let (mw, mh) = (CVPixelBufferGetWidth(buffer), CVPixelBufferGetHeight(buffer));
                        let stride = CVPixelBufferGetBytesPerRow(buffer);
                        let base = CVPixelBufferGetBaseAddress(buffer);
                        if !base.is_null() && mw > 0 && mh > 0 {
                            let mut matte = Vec::with_capacity(mw * mh);
                            for y in 0..mh {
                                matte.extend_from_slice(std::slice::from_raw_parts(base.add(y * stride), mw));
                            }
                            found = Some((matte, mw, mh));
                        }
                        CVPixelBufferUnlockBaseAddress(buffer, 1);
                    }
                }
            }
        }
        if !handler.is_null() {
            let _: () = msg_send![handler, release];
        }
        if !request.is_null() {
            let _: () = msg_send![request, release];
        }
        found
    });
    unsafe { CVPixelBufferRelease(pb) };
    out
}

/// kCVPixelFormatType_OneComponent32Float.
const ONE_COMPONENT_32F: u32 = u32::from_be_bytes(*b"L00f");

/// A one-component mask buffer (8-bit or 32-bit float) as coverage 0..1, with its size.
unsafe fn mask_of(buffer: *mut CVBuffer) -> Option<(Vec<f32>, usize, usize)> {
    if buffer.is_null() {
        return None;
    }
    let format = unsafe { CVPixelBufferGetPixelFormatType(buffer) };
    if (format != ONE_COMPONENT_8 && format != ONE_COMPONENT_32F)
        || unsafe { CVPixelBufferLockBaseAddress(buffer, 1) } != 0
    {
        return None;
    }
    let (w, h) = unsafe { (CVPixelBufferGetWidth(buffer), CVPixelBufferGetHeight(buffer)) };
    let stride = unsafe { CVPixelBufferGetBytesPerRow(buffer) };
    let base = unsafe { CVPixelBufferGetBaseAddress(buffer) };
    let mut out = None;
    if !base.is_null() && w > 0 && h > 0 {
        let mut m = Vec::with_capacity(w * h);
        for y in 0..h {
            let row = unsafe { base.add(y * stride) };
            if format == ONE_COMPONENT_8 {
                m.extend(unsafe { std::slice::from_raw_parts(row, w) }.iter().map(|v| *v as f32 / 255.0));
            } else {
                m.extend(unsafe { std::slice::from_raw_parts(row as *const f32, w) }.iter().map(|v| v.clamp(0.0, 1.0)));
            }
        }
        out = Some((m, w, h));
    }
    unsafe { CVPixelBufferUnlockBaseAddress(buffer, 1) };
    out
}

/// The foreground's separate things in an RGBA picture (Apple's subject lifting, macOS 14 and
/// later: people and what they hold or have in front of them, a microphone, a mug), each as its
/// own coverage mask (0..1, row by row) at Vision's size. Empty when Vision can't say.
pub fn foreground_instances(rgba: &[u8], width: usize, height: usize) -> Vec<(Vec<f32>, usize, usize)> {
    if width == 0 || height == 0 || rgba.len() < width * height * 4 {
        return Vec::new();
    }
    let (Some(request_class), Some(handler_class), Some(array_class), Some(dict_class), Some(set_class)) = (
        AnyClass::get(c"VNGenerateForegroundInstanceMaskRequest"),
        AnyClass::get(c"VNImageRequestHandler"),
        AnyClass::get(c"NSArray"),
        AnyClass::get(c"NSDictionary"),
        AnyClass::get(c"NSIndexSet"),
    ) else {
        return Vec::new();
    };
    let mut bgra = vec![0u8; width * height * 4];
    for (d, s) in bgra.as_chunks_mut::<4>().0.iter_mut().zip(rgba.as_chunks::<4>().0) {
        d.copy_from_slice(&[s[2], s[1], s[0], 255]);
    }
    let mut pb: *mut CVBuffer = std::ptr::null_mut();
    let made = unsafe {
        CVPixelBufferCreateWithBytes(
            std::ptr::null(),
            width,
            height,
            BGRA,
            bgra.as_mut_ptr() as *mut c_void,
            width * 4,
            std::ptr::null(),
            std::ptr::null_mut(),
            std::ptr::null(),
            &mut pb,
        )
    };
    if made != 0 || pb.is_null() {
        return Vec::new();
    }
    let out = autoreleasepool(|_| unsafe {
        let request: *mut AnyObject = msg_send![request_class, new];
        let options: *mut AnyObject = msg_send![dict_class, dictionary];
        let handler: *mut AnyObject = msg_send![handler_class, alloc];
        let handler: *mut AnyObject = msg_send![handler, initWithCVPixelBuffer: pb, options: options];
        let mut found = Vec::new();
        if !request.is_null() && !handler.is_null() {
            let requests: *mut AnyObject = msg_send![array_class, arrayWithObject: request];
            let mut error: *mut AnyObject = std::ptr::null_mut();
            let ok: bool = msg_send![handler, performRequests: requests, error: &mut error];
            let results: *mut AnyObject = if ok { msg_send![request, results] } else { std::ptr::null_mut() };
            let n: usize = if results.is_null() { 0 } else { msg_send![results, count] };
            if n > 0 {
                let obs: *mut AnyObject = msg_send![results, objectAtIndex: 0usize];
                let all: *mut AnyObject = msg_send![obs, allInstances];
                if !all.is_null() {
                    // (NSNotFound ends the walk)
                    let mut i: usize = msg_send![all, firstIndex];
                    while i != usize::MAX && i as isize != isize::MAX {
                        let one: *mut AnyObject = msg_send![set_class, indexSetWithIndex: i];
                        let mut error: *mut AnyObject = std::ptr::null_mut();
                        let buffer: *mut CVBuffer = msg_send![obs, generateMaskForInstances: one, error: &mut error];
                        if let Some(m) = mask_of(buffer) {
                            found.push(m);
                        }
                        i = msg_send![all, indexGreaterThanIndex: i];
                    }
                }
            }
        }
        if !handler.is_null() {
            let _: () = msg_send![handler, release];
        }
        if !request.is_null() {
            let _: () = msg_send![request, release];
        }
        found
    });
    unsafe { CVPixelBufferRelease(pb) };
    out
}

/// Apple's person segmentation over a run of frames, as Live's camera background finds the
/// person (the Effect Stack tracker's `person-vision`): one request at the quality asked (0
/// fast, 1 balanced, 2 accurate) through a sequence handler, so the mask stays steady from frame
/// to frame, and the mask as Vision gives it (one byte a pixel, Vision's own size). Made for one
/// run, on one thread.
pub struct PersonSequence {
    request: *mut AnyObject,
    sequence: *mut AnyObject,
}

impl PersonSequence {
    pub fn new(quality: u32) -> Option<PersonSequence> {
        let request_class = AnyClass::get(c"VNGeneratePersonSegmentationRequest")?;
        let sequence_class = AnyClass::get(c"VNSequenceRequestHandler")?;
        let (request, sequence) = autoreleasepool(|_| unsafe {
            let request: *mut AnyObject = msg_send![request_class, new];
            let sequence: *mut AnyObject = msg_send![sequence_class, new];
            if !request.is_null() {
                // (VNGeneratePersonSegmentationRequestQualityLevelAccurate 0, Balanced 1, Fast 2)
                let level: usize = match quality {
                    0 => 2,
                    2 => 0,
                    _ => 1,
                };
                let _: () = msg_send![request, setQualityLevel: level];
                let _: () = msg_send![request, setOutputPixelFormat: ONE_COMPONENT_8];
            }
            (request, sequence)
        });
        if request.is_null() || sequence.is_null() {
            unsafe {
                if !request.is_null() {
                    let _: () = msg_send![request, release];
                }
                if !sequence.is_null() {
                    let _: () = msg_send![sequence, release];
                }
            }
            return None;
        }
        Some(PersonSequence { request, sequence })
    }

    /// The person in the next frame (RGBA, `width`×`height`, as given: no scaling here): the
    /// mask's bytes (255 the person) and size. `None` when Vision can't say.
    pub fn next(&mut self, rgba: &[u8], width: usize, height: usize) -> Option<(Vec<u8>, usize, usize)> {
        if width == 0 || height == 0 || rgba.len() < width * height * 4 {
            return None;
        }
        let mut bgra = vec![0u8; width * height * 4];
        for (d, s) in bgra.as_chunks_mut::<4>().0.iter_mut().zip(rgba.as_chunks::<4>().0) {
            *d = [s[2], s[1], s[0], 255];
        }
        self.next_bgra(&mut bgra, width, height, width * 4)
    }

    /// [`PersonSequence::next`] for a BGRA picture with rows `stride` bytes apart (read, not
    /// changed: Vision wraps the bytes as they are).
    pub fn next_bgra(
        &mut self,
        bgra: &mut [u8],
        width: usize,
        height: usize,
        stride: usize,
    ) -> Option<(Vec<u8>, usize, usize)> {
        if width == 0 || height == 0 || stride < width * 4 || bgra.len() < stride * (height - 1) + width * 4 {
            return None;
        }
        let array_class = AnyClass::get(c"NSArray")?;
        let mut pb: *mut CVBuffer = std::ptr::null_mut();
        let made = unsafe {
            CVPixelBufferCreateWithBytes(
                std::ptr::null(),
                width,
                height,
                BGRA,
                bgra.as_mut_ptr() as *mut c_void,
                stride,
                std::ptr::null(),
                std::ptr::null_mut(),
                std::ptr::null(),
                &mut pb,
            )
        };
        if made != 0 || pb.is_null() {
            return None;
        }
        let (request, sequence) = (self.request, self.sequence);
        let out = autoreleasepool(|_| unsafe {
            let requests: *mut AnyObject = msg_send![array_class, arrayWithObject: request];
            let mut error: *mut AnyObject = std::ptr::null_mut();
            let ok: bool = {
                let _turn = Segmenting::start();
                msg_send![sequence, performRequests: requests, onCVPixelBuffer: pb, error: &mut error]
            };
            if !ok {
                return None;
            }
            let results: *mut AnyObject = msg_send![request, results];
            let n: usize = if results.is_null() { 0 } else { msg_send![results, count] };
            if n == 0 {
                return None;
            }
            let obs: *mut AnyObject = msg_send![results, objectAtIndex: 0usize];
            let buffer: *mut CVBuffer = msg_send![obs, pixelBuffer];
            if buffer.is_null()
                || CVPixelBufferGetPixelFormatType(buffer) != ONE_COMPONENT_8
                || CVPixelBufferLockBaseAddress(buffer, 1) != 0
            {
                return None;
            }
            let (mw, mh) = (CVPixelBufferGetWidth(buffer), CVPixelBufferGetHeight(buffer));
            let stride = CVPixelBufferGetBytesPerRow(buffer);
            let base = CVPixelBufferGetBaseAddress(buffer);
            let mut found = None;
            if !base.is_null() && mw > 0 && mh > 0 {
                let mut m = Vec::with_capacity(mw * mh);
                for y in 0..mh {
                    m.extend_from_slice(std::slice::from_raw_parts(base.add(y * stride), mw));
                }
                found = Some((m, mw, mh));
            }
            CVPixelBufferUnlockBaseAddress(buffer, 1);
            found
        });
        unsafe { CVPixelBufferRelease(pb) };
        out
    }
}

impl Drop for PersonSequence {
    fn drop(&mut self) {
        unsafe {
            let _: () = msg_send![self.request, release];
            let _: () = msg_send![self.sequence, release];
        }
    }
}
