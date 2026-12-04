//! What a file is, by its first bytes.

#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let f = lightair_media::sniff::sniff(data);
    let _ = (f.name(), f.is_image());
});
