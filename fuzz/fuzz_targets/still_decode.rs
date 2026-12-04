//! Still pictures: probe, size, decode, and an animation's frames, from a file made of the bytes.

#![no_main]

use libfuzzer_sys::fuzz_target;
use lightair_media::still;

fuzz_target!(|data: &[u8]| {
    // the still readers take paths: one scratch file per process
    let path = std::env::temp_dir().join(format!("lightair-fuzz-still-{}", std::process::id()));
    if std::fs::write(&path, data).is_err() {
        return;
    }
    let _ = still::probe_still(&path);
    let _ = still::still_size(&path);
    // decoding a huge claimed size would only test the allocator: skip those
    if matches!(still::still_size(&path), Ok((w, h)) if (w as u64) * (h as u64) <= 16_000_000) {
        let _ = still::read_still(&path);
        if let Ok(frames) = still::still_frames(&path) {
            for f in frames.take(4) {
                let _ = f;
            }
        }
    }
    let _ = std::fs::remove_file(&path);
});
