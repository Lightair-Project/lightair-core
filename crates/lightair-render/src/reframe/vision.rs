//! What Apple's Vision finds in a picture (macOS): faces, people and the most eye-catching
//! area, each as boxes (x, y, w, h: fractions from the top left). Used to find what an
//! auto-reframe follows; elsewhere, and where Vision finds nothing, `reframe` studies motion
//! and contrast itself.

use std::ffi::c_void;

use objc2::rc::autoreleasepool;
use objc2::runtime::{AnyClass, AnyObject};
use objc2::{Encode, Encoding, RefEncode, msg_send};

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
        return Vec::new();
    };
    // Vision wants BGRA
    let mut bgra = rgba[..width * height * 4].to_vec();
    for p in bgra.as_chunks_mut::<4>().0 {
        p.swap(0, 2);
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
            if ok {
                let results: *mut AnyObject = msg_send![request, results];
                let n: usize = if results.is_null() { 0 } else { msg_send![results, count] };
                let mut take = |obs: *mut AnyObject| {
                    let r: CGRect = msg_send![obs, boundingBox];
                    // Vision's origin is the bottom left
                    let (x, w, h) = (r.origin.x as f32, r.size.width as f32, r.size.height as f32);
                    found.push([x, 1.0 - r.origin.y as f32 - h, w, h]);
                };
                for i in 0..n.min(16) {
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
    out
}
