//! A decoded picture as VideoToolbox gives it: an IOSurface-backed `CVPixelBuffer`, kept alive
//! by a CoreFoundation reference and handed on without copying.

use std::ffi::c_void;
use std::fmt;
use std::ptr::NonNull;

use bytes::Bytes;
use objc2_core_foundation::CFRetained;
use objc2_core_video::{
    CVPixelBuffer, CVPixelBufferGetBaseAddress, CVPixelBufferGetBaseAddressOfPlane, CVPixelBufferGetBytesPerRow,
    CVPixelBufferGetBytesPerRowOfPlane, CVPixelBufferGetHeight, CVPixelBufferGetHeightOfPlane,
    CVPixelBufferGetIOSurface, CVPixelBufferGetPixelFormatType, CVPixelBufferGetPlaneCount, CVPixelBufferGetWidth,
    CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags, CVPixelBufferUnlockBaseAddress, kCVPixelFormatType_32BGRA,
    kCVPixelFormatType_64RGBAHalf, kCVPixelFormatType_420YpCbCr8BiPlanarFullRange,
    kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange, kCVPixelFormatType_420YpCbCr10BiPlanarFullRange,
    kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange, kCVPixelFormatType_422YpCbCr10BiPlanarFullRange,
    kCVPixelFormatType_422YpCbCr10BiPlanarVideoRange, kCVPixelFormatType_4444AYpCbCr16,
};
use objc2_io_surface::IOSurfaceRef;

use crate::decode::{CpuImage, PixelFormat, Plane};
use crate::{Error, Result};

/// A retained IOSurface-backed `CVPixelBuffer` from the decoder.
///
/// Its CoreVideo formats (see [`PixelBufferRef::cv_format`]) are the decoder's outputs:
/// `420v`/`420f` (NV12), `x420`/`xf20` (P010), `x422`/`xf22` (P210), `BGRA` (8-bit with
/// alpha), `y416` (4:4:4 AYCbCr, 16-bit samples: ProRes 4444) and `RGhA` (16-bit float RGBA:
/// deep sources with alpha). Alpha in `BGRA`, `y416` and `RGhA` is straight (not premultiplied),
/// as the decoders write it.
#[derive(Clone)]
pub struct PixelBufferRef(CFRetained<CVPixelBuffer>);

// CoreVideo's buffers are reference counted thread-safely, and a decoded picture isn't written
// again once the decoder hands it over.
unsafe impl Send for PixelBufferRef {}
unsafe impl Sync for PixelBufferRef {}

impl fmt::Debug for PixelBufferRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (w, h) = self.size();
        let code = self.cv_format().to_be_bytes();
        let code: String = code.iter().map(|&b| if b.is_ascii_graphic() { b as char } else { '?' }).collect();
        write!(f, "PixelBufferRef({w}×{h} {code})")
    }
}

/// Bytes per sample in the CPU copy of a 4:4:4 picture with alpha.
const Y416_COMPONENTS: usize = 4;

impl PixelBufferRef {
    pub(crate) fn new(buffer: CFRetained<CVPixelBuffer>) -> PixelBufferRef {
        PixelBufferRef(buffer)
    }

    /// Takes over a `CVPixelBufferRef` and the one reference its caller gives up. `None` for a
    /// null pointer.
    ///
    /// # Safety
    /// `raw` must be a `CVPixelBufferRef` the caller owns one reference to.
    pub unsafe fn from_raw(raw: *mut c_void) -> Option<PixelBufferRef> {
        let ptr = NonNull::new(raw.cast::<CVPixelBuffer>())?;
        Some(PixelBufferRef(unsafe { CFRetained::from_raw(ptr) }))
    }

    /// Gives up this reference as a raw `CVPixelBufferRef` (one reference, the receiver's to
    /// release): how lightair-render's `PixelBuffer::from_raw` takes it.
    pub fn into_raw(self) -> *mut c_void {
        CFRetained::into_raw(self.0).as_ptr().cast()
    }

    /// The `CVPixelBufferRef`, borrowed (no reference given).
    pub fn as_ptr(&self) -> *mut c_void {
        (&*self.0 as *const CVPixelBuffer).cast_mut().cast()
    }

    /// The buffer itself.
    pub fn buffer(&self) -> &CVPixelBuffer {
        &self.0
    }

    /// Width and height in pixels.
    pub fn size(&self) -> (u32, u32) {
        (CVPixelBufferGetWidth(&self.0) as u32, CVPixelBufferGetHeight(&self.0) as u32)
    }

    /// The CoreVideo pixel format (`kCVPixelFormatType_…`, a fourcc).
    pub fn cv_format(&self) -> u32 {
        CVPixelBufferGetPixelFormatType(&self.0)
    }

    /// The layout [`PixelBufferRef::to_cpu`] gives, `None` for a CoreVideo format it doesn't copy.
    pub fn pixel_format(&self) -> Option<PixelFormat> {
        cpu_format(self.cv_format())
    }

    /// Whether the samples use the full range (`420f`, `xf20`, `xf22`) rather than video range.
    pub fn full_range(&self) -> bool {
        is_full_range(self.cv_format())
    }

    /// The IOSurface behind the buffer (decoder output always has one).
    pub fn io_surface(&self) -> Option<CFRetained<IOSurfaceRef>> {
        CVPixelBufferGetIOSurface(Some(&self.0))
    }

    /// Copies the picture into memory. Two-plane formats keep their layout and row padding
    /// (one copy per plane); `BGRA` comes as [`PixelFormat::Bgra8`] (alpha straight, as the
    /// decoder wrote it); `y416` comes as planar [`PixelFormat::Yuva444`] at 16 bits; `RGhA` as
    /// [`PixelFormat::Rgba16F`] (straight alpha).
    pub fn to_cpu(&self) -> Result<CpuImage> {
        let cv = self.cv_format();
        let format = cpu_format(cv).ok_or_else(|| Error::Invalid(format!("pixel format {cv:#x} can't be copied")))?;
        let (width, height) = self.size();
        let b = &*self.0;
        if unsafe { CVPixelBufferLockBaseAddress(b, CVPixelBufferLockFlags::ReadOnly) } != 0 {
            return Err(Error::Platform { what: "the picture couldn't be read", status: -1 });
        }
        let planes = if cv == kCVPixelFormatType_4444AYpCbCr16 {
            let base = CVPixelBufferGetBaseAddress(b) as *const u8;
            let stride = CVPixelBufferGetBytesPerRow(b);
            (!base.is_null()).then(|| unsafe { split_y416(base, stride, width as usize, height as usize) })
        } else if CVPixelBufferGetPlaneCount(b) > 0 {
            let mut planes = Vec::new();
            for i in 0..CVPixelBufferGetPlaneCount(b) {
                let base = CVPixelBufferGetBaseAddressOfPlane(b, i) as *const u8;
                let stride = CVPixelBufferGetBytesPerRowOfPlane(b, i);
                let rows = CVPixelBufferGetHeightOfPlane(b, i);
                if base.is_null() {
                    planes.clear();
                    break;
                }
                let data = unsafe { std::slice::from_raw_parts(base, stride * rows) };
                planes.push(Plane { data: Bytes::copy_from_slice(data), stride });
            }
            (!planes.is_empty()).then_some(planes)
        } else {
            let base = CVPixelBufferGetBaseAddress(b) as *const u8;
            let stride = CVPixelBufferGetBytesPerRow(b);
            (!base.is_null()).then(|| {
                let data = unsafe { std::slice::from_raw_parts(base, stride * height as usize) };
                vec![Plane { data: Bytes::copy_from_slice(data), stride }]
            })
        };
        unsafe { CVPixelBufferUnlockBaseAddress(b, CVPixelBufferLockFlags::ReadOnly) };
        let planes = planes.ok_or(Error::Platform { what: "the picture had no memory to read", status: -1 })?;
        Ok(CpuImage { width, height, format, planes })
    }
}

/// `y416` (A, Y, Cb, Cr per pixel, 16-bit little-endian) split into Y, Cb, Cr and A planes.
///
/// # Safety
/// `base` must point at `height` rows of `stride` bytes, each holding `width` pixels.
unsafe fn split_y416(base: *const u8, stride: usize, width: usize, height: usize) -> Vec<Plane> {
    let row = width * 2;
    let mut planes: [Vec<u8>; Y416_COMPONENTS] = std::array::from_fn(|_| vec![0; row * height]);
    let [py, pcb, pcr, pa] = &mut planes;
    for y in 0..height {
        let src = unsafe { std::slice::from_raw_parts(base.add(y * stride), width * 8) };
        let at = y * row;
        let (py, pcb, pcr, pa) =
            (&mut py[at..at + row], &mut pcb[at..at + row], &mut pcr[at..at + row], &mut pa[at..at + row]);
        // A Y Cb Cr in memory; planes in Y Cb Cr A order
        for (x, px) in src.as_chunks::<8>().0.iter().enumerate() {
            let o = x * 2;
            pa[o..o + 2].copy_from_slice(&px[0..2]);
            py[o..o + 2].copy_from_slice(&px[2..4]);
            pcb[o..o + 2].copy_from_slice(&px[4..6]);
            pcr[o..o + 2].copy_from_slice(&px[6..8]);
        }
    }
    planes.into_iter().map(|p| Plane { data: Bytes::from(p), stride: row }).collect()
}

fn cpu_format(cv: u32) -> Option<PixelFormat> {
    Some(match cv {
        x if x == kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange
            || x == kCVPixelFormatType_420YpCbCr8BiPlanarFullRange =>
        {
            PixelFormat::Nv12
        }
        x if x == kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange
            || x == kCVPixelFormatType_420YpCbCr10BiPlanarFullRange =>
        {
            PixelFormat::P010
        }
        x if x == kCVPixelFormatType_422YpCbCr10BiPlanarVideoRange
            || x == kCVPixelFormatType_422YpCbCr10BiPlanarFullRange =>
        {
            PixelFormat::P210
        }
        x if x == kCVPixelFormatType_32BGRA => PixelFormat::Bgra8,
        x if x == kCVPixelFormatType_64RGBAHalf => PixelFormat::Rgba16F,
        x if x == kCVPixelFormatType_4444AYpCbCr16 => PixelFormat::Yuva444 { depth: 16 },
        _ => return None,
    })
}

pub(crate) fn is_full_range(cv: u32) -> bool {
    cv == kCVPixelFormatType_420YpCbCr8BiPlanarFullRange
        || cv == kCVPixelFormatType_420YpCbCr10BiPlanarFullRange
        || cv == kCVPixelFormatType_422YpCbCr10BiPlanarFullRange
}
