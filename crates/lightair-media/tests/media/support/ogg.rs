//! Ogg pages written by hand, with their checksums.

fn crc(data: &[u8]) -> u32 {
    let mut c = 0u32;
    for &b in data {
        c ^= (b as u32) << 24;
        for _ in 0..8 {
            c = if c & 0x8000_0000 != 0 { (c << 1) ^ 0x04C1_1DB7 } else { c << 1 };
        }
    }
    c
}

/// One page holding whole packets (each ending on the page).
pub fn page(serial: u32, seq: u32, granule: i64, flags: u8, packets: &[&[u8]]) -> Vec<u8> {
    let mut lacing = Vec::new();
    let mut body = Vec::new();
    for p in packets {
        let mut n = p.len();
        while n >= 255 {
            lacing.push(255);
            n -= 255;
        }
        lacing.push(n as u8);
        body.extend_from_slice(p);
    }
    let mut h = b"OggS".to_vec();
    h.push(0);
    h.push(flags);
    h.extend_from_slice(&granule.to_le_bytes());
    h.extend_from_slice(&serial.to_le_bytes());
    h.extend_from_slice(&seq.to_le_bytes());
    h.extend_from_slice(&[0, 0, 0, 0]);
    h.push(lacing.len() as u8);
    h.extend_from_slice(&lacing);
    h.extend_from_slice(&body);
    let c = crc(&h);
    h[22..26].copy_from_slice(&c.to_le_bytes());
    h
}

pub const BOS: u8 = 2;
pub const EOS: u8 = 4;

pub fn opus_tags() -> Vec<u8> {
    let mut v = b"OpusTags".to_vec();
    v.extend_from_slice(&6u32.to_le_bytes());
    v.extend_from_slice(b"Tester");
    v.extend_from_slice(&0u32.to_le_bytes());
    v
}

/// A 20 ms mono Opus packet's first bytes: CELT, fullband, one frame (960 samples).
pub fn opus_packet(tag: u8) -> Vec<u8> {
    vec![0xFC, tag, 0x55, 0xAA]
}

/// An Ogg Opus file: `packets` 20 ms packets, `per_page` to a page. A page's granule is the
/// samples decoded up to its last packet (pre-skip counted as decoded); the last page's is
/// `end_granule` when given.
pub fn opus_file(pre_skip: u16, packets: usize, per_page: usize, end_granule: Option<i64>) -> Vec<u8> {
    let head = lightair_encode::audio_config::opus_head(1, pre_skip, 48000);
    let tags = opus_tags();
    let mut out = page(7, 0, 0, BOS, &[&head]);
    out.extend(page(7, 1, 0, 0, &[&tags]));
    let all: Vec<Vec<u8>> = (0..packets).map(|i| opus_packet(i as u8)).collect();
    for (seq, (k, chunk)) in (2..).zip(all.chunks(per_page).enumerate()) {
        let refs: Vec<&[u8]> = chunk.iter().map(|p| p.as_slice()).collect();
        let last = (k + 1) * per_page >= packets;
        let granule = ((k * per_page + chunk.len()) * 960) as i64;
        let granule = if last { end_granule.unwrap_or(granule) } else { granule };
        out.extend(page(7, seq, granule, if last { EOS } else { 0 }, &refs));
    }
    out
}
