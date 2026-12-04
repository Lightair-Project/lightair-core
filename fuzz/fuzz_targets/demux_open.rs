//! Every demuxer: open whatever the bytes are (by sniffing), read every packet, then seek around
//! and read again. Nothing may panic, hang or allocate without bound.

#![no_main]

use std::io::Cursor;

use libfuzzer_sys::fuzz_target;
use lightair_media::SeekMode;
use lightair_media::demux::open_source;

fuzz_target!(|data: &[u8]| {
    let Ok(mut d) = open_source(Box::new(Cursor::new(data.to_vec()))) else { return };
    let tracks = d.tracks().len();
    let _ = (d.duration_ns(), d.metadata(), d.warnings());
    let mut n = 0u32;
    while let Ok(Some(_)) = d.read() {
        n += 1;
        if n > 200_000 {
            break;
        }
    }
    if tracks == 0 {
        return;
    }
    // seek targets come from the input itself, so the fuzzer steers them
    for (i, w) in data.chunks(9).take(24).enumerate() {
        let ts = w.iter().fold(0i64, |a, &b| (a << 5) ^ b as i64) % 1_000_000_000;
        let mode = if i % 2 == 0 { SeekMode::SyncBefore } else { SeekMode::SyncAfter };
        let _ = d.seek(i % tracks, ts, mode);
        for _ in 0..8 {
            if !matches!(d.read(), Ok(Some(_))) {
                break;
            }
        }
    }
    d.select(&[0]);
    let _ = d.seek(0, 0, SeekMode::SyncBefore);
    let _ = d.read();
});
