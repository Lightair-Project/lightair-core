//! What the media engine keeps up with: several encoders at once, each fed 60 pictures a second.
//! `encode_load <seconds> <spec>...`, a spec being `codec:WxH:input:flags`, e.g. `hevc:3840x2160:nv12:off`
//! with `share` in front, encoders share the engine as Lightair's do (flags: l live, v a video, else a part)
//! (codec h264|hevc|alpha, input bgra|nv12, flags: rt|off (realtime), r (reordering), c (constant bitrate), n (a new buffer for each picture), 2 to 4 (one picture in so many)).
//! Prints, for each, the pictures left out because `encode` was still busy, and how long it took.
#[cfg(target_os = "macos")]
fn main() {
    use lightair_encode::apple::*;
    use lightair_encode::*;
    use objc2_core_foundation::{CFDictionary, CFRetained, CFString, CFType};
    use objc2_core_video::*;
    use std::ptr::NonNull;
    use std::time::{Duration, Instant};
    struct B(Vec<CFRetained<CVPixelBuffer>>);
    unsafe impl Send for B {}
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    static SHARE: share::Share = share::Share::new();
    let sharing = args[0] == "share";
    if sharing {
        args.remove(0);
    }
    let seconds: u64 = args[0].parse().unwrap();
    let begin = Instant::now() + Duration::from_millis(1500);
    let threads: Vec<_> = args[1..]
        .iter()
        .cloned()
        .map(|spec| {
            std::thread::spawn(move || {
                let p: Vec<&str> = spec.split(':').collect();
                let (w, h) = p[1].split_once('x').unwrap();
                let (w, h): (u32, u32) = (w.parse().unwrap(), h.parse().unwrap());
                let codec = if p[0] == "h264" { VideoCodec::H264 } else { VideoCodec::Hevc { main10: false } };
                let kbps = (w as u64 * h as u64 * 60 / 40_000).clamp(6_000, 80_000) as u32;
                let mut s = VideoSettings::streaming(codec, w, h, 60, kbps);
                s.realtime = p[3].contains("rt");
                s.allow_reordering = p[3].ends_with('r');
                s.constant_bitrate = p[3].contains('c');
                s.input = if p[2] == "nv12" { InputFormat::Nv12 } else { InputFormat::Bgra };
                if p[0] == "alpha" {
                    s.alpha = Some(AlphaMode::Premultiplied);
                }
                let rank = match p[3] {
                    f if f.contains('l') => share::Rank::Live,
                    f if f.contains('v') => share::Rank::Video,
                    _ => share::Rank::Part,
                };
                let seat = SHARE.sit(rank, w as u64 * h as u64, if s.allow_reordering { 3 } else { 0 });
                let (came, mut most) = (seat.clone(), 0);
                let outs = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
                let o = outs.clone();
                let enc = VideoEncoder::new(
                    s,
                    Box::new(move |_| {
                        came.came();
                        o.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                    }),
                )
                .unwrap();
                let (mut gone, mut step) = (0u64, 1);
                let pool = enc.pixel_buffer_pool().unwrap();
                let mut bufs = B(Vec::new());
                for n in 0..8usize {
                    let mut out: *mut CVPixelBuffer = std::ptr::null_mut();
                    unsafe { CVPixelBufferPool::create_pixel_buffer(None, &pool, NonNull::from(&mut out)) };
                    let b = unsafe { CFRetained::from_raw(NonNull::new(out).unwrap()) };
                    unsafe { CVPixelBufferLockBaseAddress(&b, CVPixelBufferLockFlags(0)) };
                    for plane in 0..CVPixelBufferGetPlaneCount(&b).max(1) {
                        let (base, stride, rows) = if CVPixelBufferGetPlaneCount(&b) == 0 {
                            (CVPixelBufferGetBaseAddress(&b), CVPixelBufferGetBytesPerRow(&b), h as usize)
                        } else {
                            (
                                CVPixelBufferGetBaseAddressOfPlane(&b, plane),
                                CVPixelBufferGetBytesPerRowOfPlane(&b, plane),
                                CVPixelBufferGetHeightOfPlane(&b, plane),
                            )
                        };
                        let d = unsafe { std::slice::from_raw_parts_mut(base as *mut u8, stride * rows) };
                        for (i, v) in d.iter_mut().enumerate() {
                            let (x, y) = (i % stride, i / stride);
                            *v = (((x / 64 + n) ^ (y / 48)) * 37 % 200 + (x * y + n * 7) % 9 + 20) as u8;
                        }
                    }
                    unsafe { CVPixelBufferUnlockBaseAddress(&b, CVPixelBufferLockFlags(0)) };
                    bufs.0.push(b);
                }
                let (mut out, mut total, mut worst, mut fed) = (0u64, 0f64, 0f64, 0u64);
                std::thread::sleep(begin.saturating_duration_since(Instant::now()));
                let mut slot = 0u64;
                let every = p[3].chars().find_map(|c| c.to_digit(10)).unwrap_or(1).max(1) as u64;
                while slot < seconds * 60 {
                    if !slot.is_multiple_of(every) {
                        slot += 1;
                        continue;
                    }
                    let due = begin + Duration::from_nanos(slot * 16_666_667);
                    let now = Instant::now();
                    if p[3].starts_with('m') {
                        if begin.elapsed().as_secs() >= seconds { break; }
                    } else if now < due {
                        std::thread::sleep(due - now);
                    } else if now - due > Duration::from_millis(50) {
                        out += 1;
                        slot += 1;
                        continue;
                    }
                    if sharing && !SHARE.goes(&seat, slot as i64, begin.elapsed().as_nanos() as i64) {
                        gone += 1;
                        slot += 1;
                        continue;
                    }
                    if slot > 30 {
                        most = most.max(fed - outs.load(std::sync::atomic::Ordering::Acquire));
                    }
                    seat.fed();
                    let t = Instant::now();
                    let buffer = if p[3].contains('n') {
                        // (a new one each time, as a source that keeps no pool hands them over)
                        let mut out: *mut CVPixelBuffer = std::ptr::null_mut();
                        let empty = CFDictionary::<CFString, CFType>::from_slices(&[], &[]);
                        let keys: [&CFString; 1] = unsafe { [kCVPixelBufferIOSurfacePropertiesKey] };
                        let values: [&CFType; 1] = [empty.as_ref()];
                        let attrs = CFDictionary::from_slices(&keys, &values);
                        unsafe {
                            CVPixelBufferCreate(
                                None,
                                w as usize,
                                h as usize,
                                kCVPixelFormatType_32BGRA,
                                Some(attrs.as_opaque()),
                                NonNull::from(&mut out),
                            )
                        };
                        let b = unsafe { CFRetained::from_raw(NonNull::new(out).unwrap()) };
                        unsafe { CVPixelBufferLockBaseAddress(&b, CVPixelBufferLockFlags(0)) };
                        let (base, stride) = (CVPixelBufferGetBaseAddress(&b), CVPixelBufferGetBytesPerRow(&b));
                        unsafe { std::ptr::write_bytes(base as *mut u8, slot as u8, stride * h as usize) };
                        unsafe { CVPixelBufferUnlockBaseAddress(&b, CVPixelBufferLockFlags(0)) };
                        b
                    } else {
                        bufs.0[slot as usize % 8].clone()
                    };
                    enc.encode(&buffer, slot as i64 * 16_666_667, slot.is_multiple_of(120)).unwrap();
                    let ms = t.elapsed().as_secs_f64() * 1000.0;
                    total += ms;
                    worst = worst.max(ms);
                    fed += 1;
                    slot += 1;
                    if step != SHARE.step() && rank == share::Rank::Part && w == 3840 {
                        step = SHARE.step();
                        eprintln!("  {:.1} s: one in {step}", begin.elapsed().as_secs_f64());
                    }
                }
                enc.flush();
                let rate = enc.packets() as f64 / begin.elapsed().as_secs_f64();
                format!(
                    "{spec:32} left out {:5.1} %  encode mean {:5.1} ms, worst {:5.1} ms, came out {}/{fed}, {rate:.0}/s, gave way {gone}, inside {most}, step {}",
                    out as f64 * 100.0 / slot as f64,
                    total / fed as f64,
                    worst,
                    enc.packets(),
                    SHARE.step()
                )
            })
        })
        .collect();
    for t in threads {
        println!("{}", t.join().unwrap());
    }
}
#[cfg(not(target_os = "macos"))]
fn main() {}
