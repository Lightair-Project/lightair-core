//! Clips VideoToolbox's encoder makes for the Apple and DXVA tests (macOS only): H.264 and HEVC
//! with B-frames, HEVC Main 10, ProRes. Each picture carries its own number as dark and light
//! blocks, so a decoded picture says which frame it is.

#![allow(deprecated)]

use std::path::Path;
use std::ptr::NonNull;
use std::sync::{Arc, Mutex};

use lightair_encode::apple::VideoEncoder;
use lightair_encode::encoder::{EncodedVideo, VideoOutput, VideoSettings};
use lightair_encode::{Container, Recorder, RecorderOptions, TrackFormat, TrackSpec};
use objc2_core_foundation::CFRetained;
use objc2_core_video::{
    CVPixelBuffer, CVPixelBufferGetBaseAddress, CVPixelBufferGetBaseAddressOfPlane, CVPixelBufferGetBytesPerRow,
    CVPixelBufferGetBytesPerRowOfPlane, CVPixelBufferGetHeight, CVPixelBufferGetHeightOfPlane,
    CVPixelBufferGetPlaneCount, CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags, CVPixelBufferPool,
    CVPixelBufferUnlockBaseAddress,
};

use crate::clips::{Clip, Picture, read};

/// One plane of a locked pixel buffer.
pub struct PlaneMut {
    pub base: *mut u8,
    pub stride: usize,
    pub rows: usize,
}

impl PlaneMut {
    pub fn row(&mut self, r: usize) -> &mut [u8] {
        assert!(r < self.rows);
        // SAFETY: the buffer is locked and holds `rows` rows of `stride` bytes
        unsafe { std::slice::from_raw_parts_mut(self.base.add(r * self.stride), self.stride) }
    }
}

/// Luma of picture `i` at (x, y) in 8 bits: its number as blocks along the top, a ramp below.
pub fn luma8(i: usize, x: usize, y: usize, w: usize) -> u8 {
    if y < 16 { if i >> (x / 8 % 8) & 1 == 1 { 200 } else { 40 } } else { (60 + 120 * x / w) as u8 }
}

/// Encodes `frames` pictures, filling each pool buffer with `fill(i, planes)`; the packets, in
/// decode order. `None` when this machine has no such encoder.
pub fn encode(
    settings: VideoSettings,
    frames: usize,
    fill: impl Fn(usize, &mut [PlaneMut]),
) -> Option<Vec<EncodedVideo>> {
    let got: Arc<Mutex<Vec<EncodedVideo>>> = Arc::default();
    let sink = got.clone();
    let (fps_num, fps_den) = (settings.fps_num as i64, settings.fps_den as i64);
    let enc = VideoEncoder::new(
        settings,
        Box::new(move |o| {
            if let VideoOutput::Packet(p) = o {
                sink.lock().unwrap().push(p);
            }
        }),
    )
    .ok()?;
    let pool = enc.pixel_buffer_pool()?;
    for i in 0..frames {
        let mut out: *mut CVPixelBuffer = std::ptr::null_mut();
        let rc = unsafe { CVPixelBufferPool::create_pixel_buffer(None, &pool, NonNull::from(&mut out)) };
        assert_eq!(rc, 0, "a buffer from the pool");
        let buffer = unsafe { CFRetained::from_raw(NonNull::new(out).unwrap()) };
        unsafe { CVPixelBufferLockBaseAddress(&buffer, CVPixelBufferLockFlags(0)) };
        let count = CVPixelBufferGetPlaneCount(&buffer);
        let mut planes: Vec<PlaneMut> = if count == 0 {
            vec![PlaneMut {
                base: CVPixelBufferGetBaseAddress(&buffer) as *mut u8,
                stride: CVPixelBufferGetBytesPerRow(&buffer),
                rows: CVPixelBufferGetHeight(&buffer),
            }]
        } else {
            (0..count)
                .map(|p| PlaneMut {
                    base: CVPixelBufferGetBaseAddressOfPlane(&buffer, p) as *mut u8,
                    stride: CVPixelBufferGetBytesPerRowOfPlane(&buffer, p),
                    rows: CVPixelBufferGetHeightOfPlane(&buffer, p),
                })
                .collect()
        };
        fill(i, &mut planes);
        unsafe { CVPixelBufferUnlockBaseAddress(&buffer, CVPixelBufferLockFlags(0)) };
        enc.encode(&buffer, i as i64 * 1_000_000_000 * fps_den / fps_num, i == 0).ok()?;
    }
    enc.flush();
    let packets = got.lock().unwrap().clone();
    (packets.len() == frames).then_some(packets)
}

/// Fills a BGRA buffer with grey pictures numbered `i`, alpha opaque.
pub fn grey_bgra(i: usize, planes: &mut [PlaneMut], w: usize) {
    let p = &mut planes[0];
    for y in 0..p.rows {
        let row = p.row(y);
        for x in 0..w {
            let g = luma8(i, x, y, w);
            row[x * 4..x * 4 + 4].copy_from_slice(&[g, g, g, 255]);
        }
    }
}

/// Writes the packets to a file of `container` and reads it back as a clip (no source pictures).
pub fn file(dir: &Path, name: &str, container: Container, packets: &[EncodedVideo]) -> Clip {
    let format = packets[0].format.clone().expect("the first picture carries the format");
    let spec = TrackSpec::new(TrackFormat::Video((*format).clone()));
    let path = dir.join(name);
    let mut rec = Recorder::create(&path, container, vec![spec], RecorderOptions::default()).unwrap();
    for p in packets {
        rec.write(0, p.packet()).unwrap();
    }
    rec.finish().unwrap();
    read(&path, Vec::<Picture>::new())
}
