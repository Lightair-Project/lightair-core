//! Matroska and WebM written element by element.

pub const UNKNOWN: u64 = u64::MAX;

fn id_bytes(id: u32) -> Vec<u8> {
    let b = id.to_be_bytes();
    let skip = b.iter().position(|x| *x != 0).unwrap_or(3);
    b[skip..].to_vec()
}

/// An element size as the shortest variable-length integer (or the all-ones unknown size).
fn size_bytes(n: u64) -> Vec<u8> {
    if n == UNKNOWN {
        return vec![0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF];
    }
    for len in 1..=8usize {
        if n < (1u64 << (7 * len)) - 1 {
            let v = n | (1u64 << (7 * len));
            return v.to_be_bytes()[8 - len..].to_vec();
        }
    }
    unreachable!()
}

/// An element with a body.
pub fn el(id: u32, body: &[u8]) -> Vec<u8> {
    let mut v = id_bytes(id);
    v.extend(size_bytes(body.len() as u64));
    v.extend_from_slice(body);
    v
}

/// An element whose size is "unknown" (a live segment or cluster), the body following as is.
pub fn el_unknown(id: u32, body: &[u8]) -> Vec<u8> {
    let mut v = id_bytes(id);
    v.extend(size_bytes(UNKNOWN));
    v.extend_from_slice(body);
    v
}

pub fn uint(id: u32, v: u64) -> Vec<u8> {
    let b = v.to_be_bytes();
    let skip = b.iter().position(|x| *x != 0).unwrap_or(7);
    el(id, &b[skip..])
}

/// An unsigned integer always written in `width` bytes (so a size doesn't depend on its value).
pub fn uint_fixed(id: u32, v: u64, width: usize) -> Vec<u8> {
    el(id, &v.to_be_bytes()[8 - width..])
}

pub fn float(id: u32, v: f64) -> Vec<u8> {
    el(id, &v.to_be_bytes())
}

pub fn string(id: u32, s: &str) -> Vec<u8> {
    el(id, s.as_bytes())
}

pub fn cat(parts: &[Vec<u8>]) -> Vec<u8> {
    parts.iter().flatten().copied().collect()
}

pub mod id {
    pub const EBML: u32 = 0x1A45_DFA3;
    pub const DOC_TYPE: u32 = 0x4282;
    pub const SEGMENT: u32 = 0x1853_8067;
    pub const INFO: u32 = 0x1549_A966;
    pub const TIMESTAMP_SCALE: u32 = 0x2A_D7B1;
    pub const DURATION: u32 = 0x4489;
    pub const TRACKS: u32 = 0x1654_AE6B;
    pub const TRACK_ENTRY: u32 = 0xAE;
    pub const TRACK_NUMBER: u32 = 0xD7;
    pub const TRACK_UID: u32 = 0x73C5;
    pub const TRACK_TYPE: u32 = 0x83;
    pub const DEFAULT_DURATION: u32 = 0x23_E383;
    pub const NAME: u32 = 0x536E;
    pub const LANGUAGE: u32 = 0x22_B59C;
    pub const CODEC_ID: u32 = 0x86;
    pub const CODEC_PRIVATE: u32 = 0x63A2;
    pub const CODEC_DELAY: u32 = 0x56AA;
    pub const SEEK_PRE_ROLL: u32 = 0x56BB;
    pub const VIDEO: u32 = 0xE0;
    pub const PIXEL_WIDTH: u32 = 0xB0;
    pub const PIXEL_HEIGHT: u32 = 0xBA;
    pub const ALPHA_MODE: u32 = 0x53C0;
    pub const AUDIO: u32 = 0xE1;
    pub const SAMPLING_FREQUENCY: u32 = 0xB5;
    pub const CHANNELS: u32 = 0x9F;
    pub const CUES: u32 = 0x1C53_BB6B;
    pub const CUE_POINT: u32 = 0xBB;
    pub const CUE_TIME: u32 = 0xB3;
    pub const CUE_TRACK_POSITIONS: u32 = 0xB7;
    pub const CUE_TRACK: u32 = 0xF7;
    pub const CUE_CLUSTER_POSITION: u32 = 0xF1;
    pub const CLUSTER: u32 = 0x1F43_B675;
    pub const TIMESTAMP: u32 = 0xE7;
    pub const SIMPLE_BLOCK: u32 = 0xA3;
    pub const BLOCK_GROUP: u32 = 0xA0;
    pub const BLOCK: u32 = 0xA1;
    pub const BLOCK_DURATION: u32 = 0x9B;
    pub const REFERENCE_BLOCK: u32 = 0xFB;
    pub const BLOCK_ADDITIONS: u32 = 0x75A1;
    pub const BLOCK_MORE: u32 = 0xA6;
    pub const BLOCK_ADD_ID: u32 = 0xEE;
    pub const BLOCK_ADDITIONAL: u32 = 0xA5;
}

/// A `TrackEntry`.
pub fn track(number: u64, ty: u64, codec_id: &str, extra: &[Vec<u8>]) -> Vec<u8> {
    let mut parts = vec![
        uint(id::TRACK_NUMBER, number),
        uint(id::TRACK_UID, number + 1000),
        uint(id::TRACK_TYPE, ty),
        string(id::CODEC_ID, codec_id),
    ];
    parts.extend(extra.iter().cloned());
    el(id::TRACK_ENTRY, &cat(&parts))
}

pub fn video_settings(width: u64, height: u64, extra: &[Vec<u8>]) -> Vec<u8> {
    let mut parts = vec![uint(id::PIXEL_WIDTH, width), uint(id::PIXEL_HEIGHT, height)];
    parts.extend(extra.iter().cloned());
    el(id::VIDEO, &cat(&parts))
}

pub fn audio_settings(rate: f64, channels: u64) -> Vec<u8> {
    el(id::AUDIO, &cat(&[float(id::SAMPLING_FREQUENCY, rate), uint(id::CHANNELS, channels)]))
}

/// How a block's frames are laced together.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Lacing {
    None,
    Xiph,
    Fixed,
    Ebml,
}

fn vint(v: u64) -> Vec<u8> {
    size_bytes(v)
}

/// A signed EBML-lacing size difference.
fn svint(d: i64) -> Vec<u8> {
    for len in 1..=8usize {
        let bias = (1i64 << (7 * len - 1)) - 1;
        if d >= -bias && d <= bias {
            let raw = (d + bias) as u64 | (1u64 << (7 * len));
            return raw.to_be_bytes()[8 - len..].to_vec();
        }
    }
    unreachable!()
}

fn lace(frames: &[Vec<u8>], lacing: Lacing) -> Vec<u8> {
    if lacing == Lacing::None {
        return frames[0].clone();
    }
    let mut v = vec![(frames.len() - 1) as u8];
    match lacing {
        Lacing::Xiph => {
            for f in &frames[..frames.len() - 1] {
                let mut n = f.len();
                while n >= 255 {
                    v.push(255);
                    n -= 255;
                }
                v.push(n as u8);
            }
        }
        Lacing::Ebml => {
            v.extend(vint(frames[0].len() as u64));
            for w in frames[..frames.len() - 1].windows(2) {
                v.extend(svint(w[1].len() as i64 - w[0].len() as i64));
            }
        }
        _ => {}
    }
    for f in frames {
        v.extend_from_slice(f);
    }
    v
}

/// A block of one track in a cluster.
#[derive(Clone)]
pub struct Blk {
    pub track: u64,
    /// Relative to its cluster's timestamp.
    pub rel: i16,
    pub key: bool,
    pub lacing: Lacing,
    pub frames: Vec<Vec<u8>>,
    pub duration: Option<u64>,
    /// VP9 alpha: the alpha frame, written as `BlockAdditions` 1 (which makes it a `BlockGroup`).
    pub alpha: Option<Vec<u8>>,
}

impl Blk {
    pub fn new(track: u64, rel: i16, key: bool, frame: &[u8]) -> Blk {
        Blk { track, rel, key, lacing: Lacing::None, frames: vec![frame.to_vec()], duration: None, alpha: None }
    }

    pub fn laced(track: u64, rel: i16, lacing: Lacing, frames: &[&[u8]]) -> Blk {
        Blk {
            track,
            rel,
            key: true,
            lacing,
            frames: frames.iter().map(|f| f.to_vec()).collect(),
            duration: None,
            alpha: None,
        }
    }

    pub fn duration(mut self, d: u64) -> Blk {
        self.duration = Some(d);
        self
    }

    pub fn alpha(mut self, a: &[u8]) -> Blk {
        self.alpha = Some(a.to_vec());
        self
    }

    fn encode(&self) -> Vec<u8> {
        let mut head = vint(self.track);
        head.extend_from_slice(&self.rel.to_be_bytes());
        let lace_bits = match self.lacing {
            Lacing::None => 0,
            Lacing::Xiph => 1,
            Lacing::Fixed => 2,
            Lacing::Ebml => 3,
        };
        let grouped = self.duration.is_some() || self.alpha.is_some();
        let flags = (if self.key && !grouped { 0x80 } else { 0 }) | (lace_bits << 1);
        head.push(flags);
        head.extend(lace(&self.frames, self.lacing));
        if !grouped {
            return el(id::SIMPLE_BLOCK, &head);
        }
        let mut parts = vec![el(id::BLOCK, &head)];
        if let Some(d) = self.duration {
            parts.push(uint(id::BLOCK_DURATION, d));
        }
        if !self.key {
            parts.push(el(id::REFERENCE_BLOCK, &[0]));
        }
        if let Some(a) = &self.alpha {
            let more = cat(&[uint(id::BLOCK_ADD_ID, 1), el(id::BLOCK_ADDITIONAL, a)]);
            parts.push(el(id::BLOCK_ADDITIONS, &el(id::BLOCK_MORE, &more)));
        }
        el(id::BLOCK_GROUP, &cat(&parts))
    }
}

#[derive(Clone)]
pub struct Cluster {
    pub time: u64,
    pub blocks: Vec<Blk>,
}

pub struct Mkv {
    pub doctype: String,
    /// Nanoseconds per timestamp tick.
    pub scale: u64,
    pub duration: Option<f64>,
    pub tracks: Vec<Vec<u8>>,
    pub clusters: Vec<Cluster>,
    /// One cue per cluster for these track numbers.
    pub cues_for: Vec<u64>,
    /// The segment and every cluster of unknown size, as a live encoder writes them.
    pub live: bool,
}

impl Mkv {
    pub fn new(tracks: Vec<Vec<u8>>, clusters: Vec<Cluster>) -> Mkv {
        Mkv {
            doctype: "matroska".into(),
            scale: 1_000_000,
            duration: None,
            tracks,
            clusters,
            cues_for: vec![],
            live: false,
        }
    }

    pub fn webm(mut self) -> Mkv {
        self.doctype = "webm".into();
        self
    }

    pub fn duration(mut self, ticks: f64) -> Mkv {
        self.duration = Some(ticks);
        self
    }

    pub fn cues(mut self, tracks: &[u64]) -> Mkv {
        self.cues_for = tracks.to_vec();
        self
    }

    pub fn live(mut self) -> Mkv {
        self.live = true;
        self
    }

    pub fn header() -> Vec<u8> {
        Mkv::header_for("matroska")
    }

    fn header_for(doctype: &str) -> Vec<u8> {
        el(id::EBML, &string(id::DOC_TYPE, doctype))
    }

    pub fn build(&self) -> Vec<u8> {
        let mut info = vec![uint(id::TIMESTAMP_SCALE, self.scale)];
        if let Some(d) = self.duration {
            info.push(float(id::DURATION, d));
        }
        let info = el(id::INFO, &cat(&info));
        let tracks = el(id::TRACKS, &cat(&self.tracks));
        let clusters: Vec<Vec<u8>> = self
            .clusters
            .iter()
            .map(|c| {
                let mut body = uint(id::TIMESTAMP, c.time);
                for b in &c.blocks {
                    body.extend(b.encode());
                }
                if self.live { el_unknown(id::CLUSTER, &body) } else { el(id::CLUSTER, &body) }
            })
            .collect();
        let cues_len = |first: u64| -> Vec<u8> {
            if self.cues_for.is_empty() {
                return Vec::new();
            }
            let mut pos = first;
            let mut points = Vec::new();
            for (c, bytes) in self.clusters.iter().zip(&clusters) {
                for t in &self.cues_for {
                    let tp = cat(&[uint(id::CUE_TRACK, *t), uint_fixed(id::CUE_CLUSTER_POSITION, pos, 4)]);
                    points
                        .push(el(id::CUE_POINT, &cat(&[uint(id::CUE_TIME, c.time), el(id::CUE_TRACK_POSITIONS, &tp)])));
                }
                pos += bytes.len() as u64;
            }
            el(id::CUES, &cat(&points))
        };
        let before = info.len() as u64 + tracks.len() as u64;
        let cues_size = cues_len(0).len() as u64;
        let cues = cues_len(before + cues_size);
        let body = cat(&[info, tracks, cues, cat(&clusters)]);
        let seg = if self.live { el_unknown(id::SEGMENT, &body) } else { el(id::SEGMENT, &body) };
        cat(&[Mkv::header_for(&self.doctype), seg])
    }
}
