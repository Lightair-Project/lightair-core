//! MP4 and QuickTime files written box by box: sample tables, edit lists and fragments exactly
//! as a test wants them, with sample payloads that carry their own number.

use lightair_encode::audio_config::{aac_specific_config, es_descriptor};

pub fn bx(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut v = ((body.len() + 8) as u32).to_be_bytes().to_vec();
    v.extend_from_slice(kind);
    v.extend_from_slice(body);
    v
}

pub fn full(kind: &[u8; 4], version: u8, flags: u32, body: &[u8]) -> Vec<u8> {
    let mut b = vec![version, (flags >> 16) as u8, (flags >> 8) as u8, flags as u8];
    b.extend_from_slice(body);
    bx(kind, &b)
}

pub fn cat(parts: &[Vec<u8>]) -> Vec<u8> {
    parts.iter().flatten().copied().collect()
}

fn u16b(v: u16) -> [u8; 2] {
    v.to_be_bytes()
}

fn u32b(v: u32) -> [u8; 4] {
    v.to_be_bytes()
}

/// A video sample entry (`avc1`, `jpeg`, `ap4h`…) with child boxes after the fixed fields.
pub fn video_entry(fourcc: &[u8; 4], width: u16, height: u16, depth: u16, children: &[Vec<u8>]) -> Vec<u8> {
    let mut b = vec![0u8; 6];
    b.extend_from_slice(&u16b(1)); // data reference index
    b.extend_from_slice(&[0u8; 16]);
    b.extend_from_slice(&u16b(width));
    b.extend_from_slice(&u16b(height));
    b.extend_from_slice(&u32b(0x0048_0000));
    b.extend_from_slice(&u32b(0x0048_0000));
    b.extend_from_slice(&u32b(0));
    b.extend_from_slice(&u16b(1)); // frame count
    b.extend_from_slice(&[0u8; 32]);
    b.extend_from_slice(&u16b(depth));
    b.extend_from_slice(&(-1i16).to_be_bytes());
    for c in children {
        b.extend_from_slice(c);
    }
    bx(fourcc, &b)
}

/// A version 0 sound sample entry.
pub fn audio_entry(fourcc: &[u8; 4], channels: u16, bits: u16, rate: u32, children: &[Vec<u8>]) -> Vec<u8> {
    let mut b = vec![0u8; 6];
    b.extend_from_slice(&u16b(1));
    b.extend_from_slice(&[0u8; 8]); // version, revision, vendor
    b.extend_from_slice(&u16b(channels));
    b.extend_from_slice(&u16b(bits));
    b.extend_from_slice(&[0u8; 4]);
    b.extend_from_slice(&u32b(rate << 16));
    for c in children {
        b.extend_from_slice(c);
    }
    bx(fourcc, &b)
}

/// An `mp4a` entry for AAC-LC.
pub fn aac_entry(rate: u32, channels: u16) -> Vec<u8> {
    let asc = aac_specific_config(rate, channels as u32);
    let esds = full(b"esds", 0, 0, &es_descriptor(1, &asc, 128_000));
    audio_entry(b"mp4a", channels, 16, rate, &[esds])
}

/// `colr` of type `nclx`.
pub fn colr_nclx(primaries: u16, transfer: u16, matrix: u16, full_range: bool) -> Vec<u8> {
    let mut b = b"nclx".to_vec();
    for v in [primaries, transfer, matrix] {
        b.extend_from_slice(&u16b(v));
    }
    b.push(if full_range { 0x80 } else { 0 });
    bx(b"colr", &b)
}

pub fn pasp(h: u32, v: u32) -> Vec<u8> {
    let mut b = u32b(h).to_vec();
    b.extend_from_slice(&u32b(v));
    bx(b"pasp", &b)
}

/// One sample: its length, duration and composition offset (both in the track's timescale)
/// and whether decoding can start there.
#[derive(Clone, Debug)]
pub struct Smp {
    pub size: u32,
    pub dur: u32,
    pub cts: i32,
    pub sync: bool,
}

impl Smp {
    pub fn new(dur: u32) -> Smp {
        Smp { size: 8, dur, cts: 0, sync: true }
    }

    pub fn cts(mut self, cts: i32) -> Smp {
        self.cts = cts;
        self
    }

    pub fn delta(mut self) -> Smp {
        self.sync = false;
        self
    }

    pub fn size(mut self, size: u32) -> Smp {
        self.size = size;
        self
    }
}

/// An `elst` entry: length in the movie's timescale, start in the track's (-1: an empty edit).
#[derive(Clone, Copy, Debug)]
pub struct Edit {
    pub duration: u32,
    pub media_time: i32,
}

/// A track. The payload of sample `i` is `size` bytes of `i as u8` (`tag` added).
#[derive(Clone)]
pub struct Trk {
    pub id: u32,
    pub handler: [u8; 4],
    pub handler_name: String,
    pub name: Option<String>,
    pub language: u16,
    pub timescale: u32,
    pub entry: Vec<u8>,
    pub samples: Vec<Smp>,
    pub edits: Vec<Edit>,
    /// `tkhd`'s a, b, u, c, d, v, x, y, w (16.16, the last two 2.30).
    pub matrix: [i32; 9],
    pub tag: u8,
    /// `tkhd`'s enabled flag.
    pub enabled: bool,
    /// All samples as one size (PCM: a frame), written as `stsz`'s single size.
    pub const_size: Option<u32>,
}

/// "und" packed into the 15-bit language code.
pub const UND: u16 = 0x55c4;

pub const IDENTITY: [i32; 9] = [0x10000, 0, 0, 0, 0x10000, 0, 0, 0, 0x4000_0000];

impl Trk {
    pub fn video(id: u32, timescale: u32, entry: Vec<u8>, samples: Vec<Smp>) -> Trk {
        Trk::new(id, *b"vide", "VideoHandler", timescale, entry, samples)
    }

    pub fn audio(id: u32, timescale: u32, entry: Vec<u8>, samples: Vec<Smp>) -> Trk {
        Trk::new(id, *b"soun", "SoundHandler", timescale, entry, samples)
    }

    fn new(id: u32, handler: [u8; 4], name: &str, timescale: u32, entry: Vec<u8>, samples: Vec<Smp>) -> Trk {
        Trk {
            id,
            handler,
            handler_name: name.into(),
            name: None,
            language: UND,
            timescale,
            entry,
            samples,
            edits: Vec::new(),
            matrix: IDENTITY,
            tag: 0,
            enabled: true,
            const_size: None,
        }
    }

    pub fn edits(mut self, edits: &[Edit]) -> Trk {
        self.edits = edits.to_vec();
        self
    }

    pub fn named(mut self, name: &str) -> Trk {
        self.name = Some(name.into());
        self
    }

    pub fn handler_name(mut self, name: &str) -> Trk {
        self.handler_name = name.into();
        self
    }

    pub fn matrix(mut self, m: [i32; 9]) -> Trk {
        self.matrix = m;
        self
    }

    pub fn disabled(mut self) -> Trk {
        self.enabled = false;
        self
    }

    pub fn tag(mut self, tag: u8) -> Trk {
        self.tag = tag;
        self
    }

    pub fn media_duration(&self) -> u64 {
        self.samples.iter().map(|s| s.dur as u64).sum()
    }

    /// The bytes of every sample, one after another.
    pub fn payload(&self) -> Vec<u8> {
        let mut v = Vec::new();
        for (i, s) in self.samples.iter().enumerate() {
            v.extend(std::iter::repeat_n((i as u8).wrapping_add(self.tag), s.size as usize));
        }
        v
    }

    fn mdia(&self, offset: u32) -> Vec<u8> {
        let mut mdhd = Vec::new();
        mdhd.extend_from_slice(&[0u8; 8]);
        mdhd.extend_from_slice(&u32b(self.timescale));
        mdhd.extend_from_slice(&u32b(self.media_duration() as u32));
        mdhd.extend_from_slice(&u16b(self.language));
        mdhd.extend_from_slice(&[0, 0]);
        let mut hdlr = vec![0u8; 4]; // pre_defined
        hdlr.extend_from_slice(&self.handler);
        hdlr.extend_from_slice(&[0u8; 12]);
        hdlr.extend_from_slice(self.handler_name.as_bytes());
        hdlr.push(0);
        let n = self.samples.len() as u32;

        let mut stts = Vec::new();
        let mut runs: Vec<(u32, u32)> = Vec::new();
        for s in &self.samples {
            match runs.last_mut() {
                Some((c, d)) if *d == s.dur => *c += 1,
                _ => runs.push((1, s.dur)),
            }
        }
        stts.extend_from_slice(&u32b(runs.len() as u32));
        for (c, d) in runs {
            stts.extend_from_slice(&u32b(c));
            stts.extend_from_slice(&u32b(d));
        }

        let mut stbl =
            vec![full(b"stsd", 0, 0, &cat(&[u32b(1).to_vec(), self.entry.clone()])), full(b"stts", 0, 0, &stts)];
        if self.samples.iter().any(|s| s.cts != 0) {
            let mut b = u32b(n).to_vec();
            for s in &self.samples {
                b.extend_from_slice(&u32b(1));
                b.extend_from_slice(&s.cts.to_be_bytes());
            }
            // version 1: signed offsets
            stbl.push(full(b"ctts", 1, 0, &b));
        }
        if self.samples.iter().any(|s| !s.sync) {
            let sync: Vec<u32> = (0..n).filter(|&i| self.samples[i as usize].sync).map(|i| i + 1).collect();
            let mut b = u32b(sync.len() as u32).to_vec();
            for s in sync {
                b.extend_from_slice(&u32b(s));
            }
            stbl.push(full(b"stss", 0, 0, &b));
        }
        // every sample in one chunk
        stbl.push(full(b"stsc", 0, 0, &cat(&[u32b(1).to_vec(), u32b(1).to_vec(), u32b(n).to_vec(), u32b(1).to_vec()])));
        let mut stsz = Vec::new();
        match self.const_size {
            Some(sz) => {
                stsz.extend_from_slice(&u32b(sz));
                stsz.extend_from_slice(&u32b(n));
            }
            None => {
                stsz.extend_from_slice(&u32b(0));
                stsz.extend_from_slice(&u32b(n));
                for s in &self.samples {
                    stsz.extend_from_slice(&u32b(s.size));
                }
            }
        }
        stbl.push(full(b"stsz", 0, 0, &stsz));
        stbl.push(full(b"stco", 0, 0, &cat(&[u32b(1).to_vec(), u32b(offset).to_vec()])));
        let minf = bx(b"minf", &bx(b"stbl", &cat(&stbl)));
        bx(b"mdia", &cat(&[full(b"mdhd", 0, 0, &mdhd), full(b"hdlr", 0, 0, &hdlr), minf]))
    }

    fn trak(&self, offset: u32, movie_timescale: u32) -> Vec<u8> {
        let movie_dur = self.media_duration() * movie_timescale as u64 / self.timescale as u64;
        let mut tkhd = Vec::new();
        tkhd.extend_from_slice(&[0u8; 8]);
        tkhd.extend_from_slice(&u32b(self.id));
        tkhd.extend_from_slice(&[0u8; 4]);
        tkhd.extend_from_slice(&u32b(movie_dur as u32));
        tkhd.extend_from_slice(&[0u8; 8 + 8]);
        for m in self.matrix {
            tkhd.extend_from_slice(&m.to_be_bytes());
        }
        tkhd.extend_from_slice(&u32b(0));
        tkhd.extend_from_slice(&u32b(0));
        let mut parts = vec![full(b"tkhd", 0, if self.enabled { 3 } else { 2 }, &tkhd)];
        if !self.edits.is_empty() {
            let mut e = u32b(self.edits.len() as u32).to_vec();
            for ed in &self.edits {
                e.extend_from_slice(&u32b(ed.duration));
                e.extend_from_slice(&ed.media_time.to_be_bytes());
                e.extend_from_slice(&u32b(0x0001_0000));
            }
            parts.push(bx(b"edts", &full(b"elst", 0, 0, &e)));
        }
        parts.push(self.mdia(offset));
        if let Some(n) = &self.name {
            parts.push(bx(b"udta", &bx(b"name", n.as_bytes())));
        }
        bx(b"trak", &cat(&parts))
    }
}

fn mvhd(timescale: u32, duration: u32) -> Vec<u8> {
    let mut b = vec![0u8; 8];
    b.extend_from_slice(&u32b(timescale));
    b.extend_from_slice(&u32b(duration));
    b.extend_from_slice(&u32b(0x0001_0000));
    b.extend_from_slice(&u16b(0x0100));
    b.extend_from_slice(&[0u8; 10]);
    for m in IDENTITY {
        b.extend_from_slice(&m.to_be_bytes());
    }
    b.extend_from_slice(&[0u8; 24]);
    b.extend_from_slice(&u32b(99));
    full(b"mvhd", 0, 0, &b)
}

pub fn ftyp(brand: &[u8; 4]) -> Vec<u8> {
    let mut b = brand.to_vec();
    b.extend_from_slice(&u32b(0));
    b.extend_from_slice(brand);
    bx(b"ftyp", &b)
}

/// A progressive file.
pub struct Mp4 {
    pub brand: [u8; 4],
    pub movie_timescale: u32,
    pub tracks: Vec<Trk>,
    /// Boxes put inside `moov` after the tracks (`udta`, `meta`).
    pub moov_extra: Vec<Vec<u8>>,
}

impl Mp4 {
    pub fn new(tracks: Vec<Trk>) -> Mp4 {
        Mp4 { brand: *b"isom", movie_timescale: 1000, tracks, moov_extra: Vec::new() }
    }

    pub fn brand(mut self, brand: &[u8; 4]) -> Mp4 {
        self.brand = *brand;
        self
    }

    fn moov(&self, first_offset: u32) -> Vec<u8> {
        let mut offset = first_offset;
        let dur = self
            .tracks
            .iter()
            .map(|t| t.media_duration() * self.movie_timescale as u64 / t.timescale as u64)
            .max()
            .unwrap_or(0);
        let mut parts = vec![mvhd(self.movie_timescale, dur as u32)];
        for t in &self.tracks {
            parts.push(t.trak(offset, self.movie_timescale));
            offset += t.payload().len() as u32;
        }
        parts.extend(self.moov_extra.iter().cloned());
        bx(b"moov", &cat(&parts))
    }

    fn mdat(&self) -> Vec<u8> {
        let body: Vec<u8> = self.tracks.iter().flat_map(|t| t.payload()).collect();
        bx(b"mdat", &body)
    }

    /// `moov` before the media (a file made for streaming).
    pub fn build(&self) -> Vec<u8> {
        let ftyp = ftyp(&self.brand);
        let moov_len = self.moov(0).len();
        let first = (ftyp.len() + moov_len + 8) as u32;
        cat(&[ftyp, self.moov(first), self.mdat()])
    }

    /// `moov` after the media (a recording finished in one pass).
    pub fn build_moov_last(&self) -> Vec<u8> {
        let ftyp = ftyp(&self.brand);
        let first = (ftyp.len() + 8) as u32;
        cat(&[ftyp, self.mdat(), self.moov(first)])
    }

    /// Where track `index`'s sample `n` starts in `build()`'s bytes.
    pub fn sample_offset(&self, index: usize, n: usize) -> usize {
        let bytes = self.build();
        let first = bytes.len() - self.mdat().len() + 8;
        let before: usize = self.tracks[..index].iter().map(|t| t.payload().len()).sum();
        let within: usize = self.tracks[index].samples[..n].iter().map(|s| s.size as usize).sum();
        first + before + within
    }
}

/// `udta`'s iTunes-style gapless item: `meta`/`ilst`/`----` named `iTunSMPB`.
pub fn itun_smpb(priming: u32, padding: u32, length: u64) -> Vec<u8> {
    let text = format!(" 00000000 {priming:08X} {padding:08X} {length:016X} 00000000 00000000");
    let mean = full(b"mean", 0, 0, b"com.apple.iTunes");
    let name = full(b"name", 0, 0, b"iTunSMPB");
    let mut d = u32b(1).to_vec();
    d.extend_from_slice(&u32b(0));
    d.extend_from_slice(text.as_bytes());
    let item = bx(b"----", &cat(&[mean, name, bx(b"data", &d)]));
    let hdlr = full(b"hdlr", 0, 0, &[&[0u8; 4][..], b"mdir", &[0u8; 12], &[0u8]].concat());
    full(b"meta", 0, 0, &cat(&[hdlr, bx(b"ilst", &item)]))
}

/// A fragmented file: `moov` with no samples and `mvex`, then one `moof` and `mdat` per fragment.
/// Each fragment is a list of (track id, samples, decode time of the first).
pub struct Fragmented {
    pub tracks: Vec<Trk>,
    pub movie_timescale: u32,
    pub fragments: Vec<Vec<(u32, Vec<Smp>, u64)>>,
}

impl Fragmented {
    pub fn new(tracks: Vec<Trk>, fragments: Vec<Vec<(u32, Vec<Smp>, u64)>>) -> Fragmented {
        Fragmented { tracks, movie_timescale: 1000, fragments }
    }

    pub fn header(&self) -> Vec<u8> {
        let mut parts = vec![mvhd(self.movie_timescale, 0)];
        let mut trex = Vec::new();
        for t in &self.tracks {
            let mut empty = t.clone();
            empty.samples.clear();
            parts.push(empty.trak(0, self.movie_timescale));
            let mut b = vec![0u8; 0];
            b.extend_from_slice(&u32b(t.id));
            b.extend_from_slice(&u32b(1));
            b.extend_from_slice(&[0u8; 12]);
            trex.push(full(b"trex", 0, 0, &b));
        }
        parts.push(bx(b"mvex", &cat(&trex)));
        cat(&[ftyp(b"iso5"), bx(b"moov", &cat(&parts))])
    }

    /// Fragment `k`'s `moof` and `mdat`; the payload of sample `i` of a run is `i` plus the
    /// track's tag, so a sample is told apart by its position in its fragment.
    pub fn fragment(&self, k: usize) -> Vec<u8> {
        let build = |moof_len: u32| -> (Vec<u8>, Vec<u8>) {
            let mut trafs = Vec::new();
            let mut mdat = Vec::new();
            for (id, samples, dts) in &self.fragments[k] {
                let tag = self.tracks.iter().find(|t| t.id == *id).map_or(0, |t| t.tag);
                let tfhd = u32b(*id).to_vec();
                let tfhd = full(b"tfhd", 0, 0x2_0000, &tfhd);
                let tfdt = full(b"tfdt", 1, 0, &dts.to_be_bytes());
                let mut run = u32b(samples.len() as u32).to_vec();
                run.extend_from_slice(&(moof_len as i32 + 8 + mdat.len() as i32).to_be_bytes());
                for (i, s) in samples.iter().enumerate() {
                    run.extend_from_slice(&u32b(s.dur));
                    run.extend_from_slice(&u32b(s.size));
                    run.extend_from_slice(&u32b(if s.sync { 0x0200_0000 } else { 0x0101_0000 }));
                    run.extend_from_slice(&s.cts.to_be_bytes());
                    mdat.extend(std::iter::repeat_n((i as u8).wrapping_add(tag), s.size as usize));
                }
                let trun = full(b"trun", 1, 0x1 | 0x100 | 0x200 | 0x400 | 0x800, &run);
                trafs.push(bx(b"traf", &cat(&[tfhd, tfdt, trun])));
            }
            let mfhd = full(b"mfhd", 0, 0, &u32b(k as u32 + 1));
            (bx(b"moof", &cat(&[vec![mfhd], trafs].concat())), bx(b"mdat", &mdat))
        };
        let len = build(0).0.len() as u32;
        let (moof, mdat) = build(len);
        cat(&[moof, mdat])
    }

    pub fn build(&self) -> Vec<u8> {
        let mut v = self.header();
        for k in 0..self.fragments.len() {
            v.extend(self.fragment(k));
        }
        v
    }
}
