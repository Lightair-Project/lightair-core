//! Sound files written by hand: WAV, RF64, AIFF, MP3 with a LAME tag, ID3v2 tags.

fn le16(v: u16) -> [u8; 2] {
    v.to_le_bytes()
}

fn le32(v: u32) -> [u8; 4] {
    v.to_le_bytes()
}

fn chunk(id: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut v = id.to_vec();
    v.extend_from_slice(&le32(body.len() as u32));
    v.extend_from_slice(body);
    if body.len() % 2 == 1 {
        v.push(0);
    }
    v
}

fn fmt_chunk(bits: u16, channels: u16, rate: u32) -> Vec<u8> {
    let mut f = le16(1).to_vec();
    f.extend_from_slice(&le16(channels));
    f.extend_from_slice(&le32(rate));
    f.extend_from_slice(&le32(rate * channels as u32 * bits as u32 / 8));
    f.extend_from_slice(&le16(channels * bits / 8));
    f.extend_from_slice(&le16(bits));
    chunk(b"fmt ", &f)
}

/// A PCM WAV file around `data`.
pub fn wav(bits: u16, channels: u16, rate: u32, data: &[u8]) -> Vec<u8> {
    let mut body = b"WAVE".to_vec();
    body.extend(fmt_chunk(bits, channels, rate));
    body.extend(chunk(b"data", data));
    let mut v = b"RIFF".to_vec();
    v.extend_from_slice(&le32(body.len() as u32));
    v.extend(body);
    v
}

/// A PCM RF64 file: sizes in `ds64`, 0xFFFFFFFF in the places a RIFF size would be.
pub fn rf64(bits: u16, channels: u16, rate: u32, data: &[u8]) -> Vec<u8> {
    let mut ds = Vec::new();
    ds.extend_from_slice(&0u64.to_le_bytes()); // riff size, unused here
    ds.extend_from_slice(&(data.len() as u64).to_le_bytes());
    ds.extend_from_slice(&(data.len() as u64 / (channels as u64 * bits as u64 / 8)).to_le_bytes());
    ds.extend_from_slice(&le32(0));
    let mut body = b"WAVE".to_vec();
    body.extend(chunk(b"ds64", &ds));
    body.extend(fmt_chunk(bits, channels, rate));
    body.extend_from_slice(b"data");
    body.extend_from_slice(&le32(u32::MAX));
    body.extend_from_slice(data);
    let mut v = b"RF64".to_vec();
    v.extend_from_slice(&le32(u32::MAX));
    v.extend(body);
    v
}

fn be_chunk(id: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut v = id.to_vec();
    v.extend_from_slice(&(body.len() as u32).to_be_bytes());
    v.extend_from_slice(body);
    if body.len() % 2 == 1 {
        v.push(0);
    }
    v
}

/// An 80-bit extended float holding a whole number (AIFF's sample rate).
fn extended(v: u32) -> [u8; 10] {
    let exp = 31 - v.leading_zeros();
    let mant = (v as u64) << (63 - exp);
    let mut b = [0u8; 10];
    b[..2].copy_from_slice(&((16383 + exp) as u16).to_be_bytes());
    b[2..].copy_from_slice(&mant.to_be_bytes());
    b
}

/// A 16-bit big-endian AIFF file around `data`.
pub fn aiff16(channels: u16, rate: u32, data: &[u8]) -> Vec<u8> {
    let frames = data.len() as u32 / (2 * channels as u32);
    let mut comm = channels.to_be_bytes().to_vec();
    comm.extend_from_slice(&frames.to_be_bytes());
    comm.extend_from_slice(&16u16.to_be_bytes());
    comm.extend_from_slice(&extended(rate));
    let mut ssnd = vec![0u8; 8];
    ssnd.extend_from_slice(data);
    let mut body = b"AIFF".to_vec();
    body.extend(be_chunk(b"COMM", &comm));
    body.extend(be_chunk(b"SSND", &ssnd));
    let mut v = b"FORM".to_vec();
    v.extend_from_slice(&(body.len() as u32).to_be_bytes());
    v.extend(body);
    v
}

/// One MPEG-1 Layer III frame at 128 kbit/s and 44.1 kHz, stereo (417 bytes), with `body`
/// after the header and side information (zeros to fill).
pub fn mp3_frame(body: &[u8]) -> Vec<u8> {
    let mut f = vec![0xFF, 0xFB, 0x90, 0x00];
    f.resize(417, 0);
    f[36..36 + body.len()].copy_from_slice(body);
    f
}

/// The first frame of an MP3 file written by an encoder that says how many samples it added
/// before and after the sound: Xing's `Info` tag with LAME's delay and padding.
pub fn lame_tag_frame(frames: u32, delay: u32, padding: u32) -> Vec<u8> {
    let mut b = b"Info".to_vec();
    b.extend_from_slice(&1u32.to_be_bytes()); // flags: frame count only
    b.extend_from_slice(&frames.to_be_bytes());
    // the LAME extension starts where the optional fields would end
    let mut lame = b"LAME3.100".to_vec();
    lame.resize(21, 0);
    lame.push((delay >> 4) as u8);
    lame.push((((delay & 0xF) << 4) | (padding >> 8)) as u8);
    lame.push(padding as u8);
    b.extend(lame);
    mp3_frame(&b)
}

/// An ID3v2.4 tag of `size` bytes after its header (padding).
pub fn id3_tag(size: usize) -> Vec<u8> {
    let mut v = b"ID3\x04\x00\x00".to_vec();
    for shift in [21, 14, 7, 0] {
        v.push(((size >> shift) & 0x7F) as u8);
    }
    v.resize(10 + size, 0);
    v
}
