//! A recorded camera's faces and skin, studied once for the looks (the Editor's beauty and
//! relight on a clip): each frame's face points as the face tracker found them and its multiclass
//! segmentation (R skin, G face skin, B hair, A person), at the file's own rate, kept in the
//! analysis cache beside the matte ([`file_for`]). The study is made by the app (the face tracker
//! is the desktop's); the renderer reads it here and hands it to the looks as Live's analysis
//! would ([`crate::feeds::FacePush`], [`crate::feeds::Segmentation`]), so they smooth and draw
//! it the same way.

use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::sequence::Media;

/// A study file's first bytes.
const MAGIC: &[u8; 8] = b"LAFACES1";

/// Where `media`'s study is kept: the whole file's, named by its content.
pub fn file_for(media: &Media) -> PathBuf {
    crate::analysis::cache_file("faces", media, (0, media.duration_ms.max(1)), "-1.faces")
}

/// `media` has been studied.
pub fn studied(media: &Media) -> bool {
    file_for(media).is_file()
}

/// One frame's study.
#[derive(Debug, Clone, Default)]
pub struct Frame {
    /// A face was found: `points` its 478 points (0–1, y down, in the upright picture).
    pub found: bool,
    pub points: Vec<[f32; 2]>,
    /// The analysed picture's size.
    pub size: (u32, u32),
    /// The multiclass segmentation, RGBA, and its size (empty when there's none).
    pub seg: Vec<u8>,
    pub seg_size: (u32, u32),
}

/// A study being written, frame after frame.
pub struct Writer {
    out: std::io::BufWriter<std::fs::File>,
    part: PathBuf,
    file: PathBuf,
}

impl Writer {
    /// A study of `media` begun, at `fps` from source time `start_ms`.
    pub fn create(media: &Media, fps: f64, start_ms: f64) -> std::io::Result<Writer> {
        let file = file_for(media);
        if let Some(d) = file.parent() {
            std::fs::create_dir_all(d)?;
        }
        let part = file.with_extension("part");
        let mut out = std::io::BufWriter::new(std::fs::File::create(&part)?);
        out.write_all(MAGIC)?;
        out.write_all(&fps.to_le_bytes())?;
        out.write_all(&start_ms.to_le_bytes())?;
        Ok(Writer { out, part, file })
    }

    /// The next frame's study.
    pub fn push(&mut self, f: &Frame) -> std::io::Result<()> {
        let mut raw = Vec::with_capacity(32 + f.points.len() * 8 + f.seg.len());
        raw.push(f.found as u8);
        raw.extend((f.points.len() as u32).to_le_bytes());
        for p in &f.points {
            raw.extend(p[0].to_le_bytes());
            raw.extend(p[1].to_le_bytes());
        }
        raw.extend(f.size.0.to_le_bytes());
        raw.extend(f.size.1.to_le_bytes());
        raw.extend(f.seg_size.0.to_le_bytes());
        raw.extend(f.seg_size.1.to_le_bytes());
        raw.extend_from_slice(&f.seg);
        let mut z = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::fast());
        z.write_all(&raw)?;
        let packed = z.finish()?;
        self.out.write_all(&(packed.len() as u32).to_le_bytes())?;
        self.out.write_all(&packed)
    }

    /// Kept: the study is found from now on.
    pub fn finish(mut self) -> std::io::Result<PathBuf> {
        self.out.flush()?;
        drop(self.out);
        std::fs::rename(&self.part, &self.file)?;
        forget(&self.file);
        Ok(self.file)
    }

    /// Given up: nothing kept.
    pub fn abandon(self) {
        drop(self.out);
        let _ = std::fs::remove_file(&self.part);
    }
}

/// A study as kept: its rate, its start, and where each frame is in the file.
pub struct Study {
    file: Mutex<std::fs::File>,
    fps: f64,
    start: f64,
    at: Vec<(u64, u32)>,
}

impl Study {
    pub fn open(path: &Path) -> Option<Study> {
        let mut f = std::fs::File::open(path).ok()?;
        let mut head = [0u8; 24];
        f.read_exact(&mut head).ok()?;
        if &head[..8] != MAGIC {
            return None;
        }
        let f64_at = |i: usize| f64::from_le_bytes(head[i..i + 8].try_into().unwrap_or_default());
        let (fps, start) = (f64_at(8), f64_at(16));
        if fps <= 0.0 {
            return None;
        }
        let len = f.metadata().ok()?.len();
        let (mut at, mut pos) = (Vec::new(), head.len() as u64);
        while pos + 4 <= len {
            f.seek(SeekFrom::Start(pos)).ok()?;
            let mut n = [0u8; 4];
            f.read_exact(&mut n).ok()?;
            let n = u32::from_le_bytes(n);
            if pos + 4 + n as u64 > len {
                break;
            }
            at.push((pos + 4, n));
            pos += 4 + n as u64;
        }
        Some(Study { file: Mutex::new(f), fps, start, at })
    }

    /// Its frames' rate.
    pub fn fps(&self) -> f64 {
        self.fps
    }

    /// The frame shown at source time `ms`: its index.
    pub fn index_at(&self, ms: f64) -> Option<usize> {
        if self.at.is_empty() {
            return None;
        }
        let i = ((ms - self.start) / (1000.0 / self.fps)).floor().max(0.0) as usize;
        Some(i.min(self.at.len() - 1))
    }

    pub fn frame(&self, i: usize) -> Option<Frame> {
        let (pos, n) = *self.at.get(i)?;
        let mut packed = vec![0u8; n as usize];
        {
            let mut f = self.file.lock().ok()?;
            f.seek(SeekFrom::Start(pos)).ok()?;
            f.read_exact(&mut packed).ok()?;
        }
        let mut raw = Vec::new();
        flate2::read::DeflateDecoder::new(&packed[..]).read_to_end(&mut raw).ok()?;
        let u32_at = |i: usize| raw.get(i..i + 4).map(|b| u32::from_le_bytes(b.try_into().unwrap_or_default()));
        let f32_at = |i: usize| raw.get(i..i + 4).map(|b| f32::from_le_bytes(b.try_into().unwrap_or_default()));
        let found = *raw.first()? != 0;
        let count = u32_at(1)? as usize;
        let mut points = Vec::with_capacity(count);
        let mut o = 5;
        for _ in 0..count {
            points.push([f32_at(o)?, f32_at(o + 4)?]);
            o += 8;
        }
        let size = (u32_at(o)?, u32_at(o + 4)?);
        let seg_size = (u32_at(o + 8)?, u32_at(o + 12)?);
        let seg = raw.get(o + 16..)?.to_vec();
        Some(Frame { found, points, size, seg, seg_size })
    }
}

fn with_kept<R>(f: impl FnOnce(&mut HashMap<PathBuf, Option<Arc<Study>>>) -> R) -> R {
    static KEPT: Mutex<Option<HashMap<PathBuf, Option<Arc<Study>>>>> = Mutex::new(None);
    let mut g = KEPT.lock().unwrap_or_else(|e| e.into_inner());
    f(g.get_or_insert_with(HashMap::new))
}

/// A study written anew: read again when next needed.
pub fn forget(file: &Path) {
    with_kept(|k| {
        k.remove(file);
    });
}

/// `media`'s study, if it has one (opened once).
pub fn of(media: &Media) -> Option<Arc<Study>> {
    let file = file_for(media);
    if let Some(s) = with_kept(|k| k.get(&file).cloned()) {
        return s;
    }
    let s = Study::open(&file).map(Arc::new);
    with_kept(|k| k.insert(file, s.clone()));
    s
}
