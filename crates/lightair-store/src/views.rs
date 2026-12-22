//! What a raw take's screens showed live (`views.bin`, docs/plans/raw-takes-as-live.md, 1c): how
//! far each screen was zoomed in and where, where its drawn pointer was, and how small the cameras
//! it shrinks were, so the Editor plays the show as it went.
//!
//! The file is a 16-byte header, then 32-byte records in time order:
//!
//! ```text
//! header:  "LAVIEWS1" · u32 version · u32 0
//! record:  u8 kind · u8 small · u16 index · u32 extra · u64 time (µs) · 4 × f32
//! ```
//!
//! little-endian. Objects and sources are named once (kind 1: their id in place of the numbers) and
//! by their index from there on. A record is written only when what it says changes; times are the
//! take's files' (its pauses left out). Records are appended and flushed often, so a take that stops
//! abruptly keeps them up to the last flush; a torn last record is ignored on reading.

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{self, BufWriter, Read, Write};
use std::path::Path;
use std::time::Duration;

use lightair_model::Id;

/// Its name in a take's folder.
pub const FILE: &str = "views.bin";

const MAGIC: &[u8; 8] = b"LAVIEWS1";
const VERSION: u32 = 1;
const HEADER: usize = 16;
const RECORD: usize = 32;

/// Changes smaller than these aren't written: under a hundredth of a pixel of a 4K picture, and
/// under one step of a colour.
const SAME_PLACE: f32 = 2e-6;
const SAME_FADE: f32 = 1e-3;

/// A part of a screen's picture (x, y, width and height, shares of it).
pub type Rect = (f32, f32, f32, f32);

/// All of a screen.
pub const WHOLE: Rect = (0.0, 0.0, 1.0, 1.0);

/// A drawn pointer: where it is in the picture shown (shares of it), how much it shows, its turn
/// (degrees), its shape (`lightair_platform::input::Shape` as a number), and the system's own
/// picture of it when that's what was drawn (which of the take's: [`PointerPicture`]).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Pointer {
    pub at: (f32, f32),
    pub opacity: f32,
    pub tilt: f32,
    pub shape: u8,
    pub picture: Option<u16>,
}

/// A picture of the system's pointer (a hand, a resize arrow, an app's own), kept in a take once
/// each: square, premultiplied RGBA, with its hot spot (shares of its side).
#[derive(Debug, Clone, PartialEq)]
pub struct PointerPicture {
    pub hot: (f32, f32),
    pub side: u32,
    pub rgba: Vec<u8>,
}

impl PointerPicture {
    fn file(folder: &Path, n: u16) -> std::path::PathBuf {
        folder.join("pointers").join(format!("{n}.bin"))
    }

    /// Keeps it as the take in `folder`'s picture `n`.
    pub fn write(&self, folder: &Path, n: u16) -> io::Result<()> {
        let mut b = Vec::with_capacity(12 + self.rgba.len());
        b.extend_from_slice(&self.side.to_le_bytes());
        b.extend_from_slice(&self.hot.0.to_le_bytes());
        b.extend_from_slice(&self.hot.1.to_le_bytes());
        b.extend_from_slice(&self.rgba);
        std::fs::create_dir_all(folder.join("pointers"))?;
        std::fs::write(Self::file(folder, n), b)
    }

    pub fn read(folder: &Path, n: u16) -> Option<PointerPicture> {
        let b = std::fs::read(Self::file(folder, n)).ok()?;
        let word = |i: usize| b.get(i * 4..i * 4 + 4).and_then(|w| w.try_into().ok());
        let side = u32::from_le_bytes(word(0)?);
        let hot = (f32::from_le_bytes(word(1)?), f32::from_le_bytes(word(2)?));
        let rgba = b[12..].to_vec();
        (side > 0 && side <= 1024 && rgba.len() == (side * side * 4) as usize).then_some(PointerPicture {
            hot,
            side,
            rgba,
        })
    }
}

/// An object drawn smaller than it's placed: its size, a share of its own, about a point of the
/// canvas (shares of it).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Shrunk {
    pub by: f32,
    pub about: (f32, f32),
}

/// What a screen object showed in a frame of the show.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Screen {
    pub object: Id,
    pub view: Rect,
    pub pointer: Option<Pointer>,
}

/// A frame of the show, as far as it isn't in the document.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Frame {
    pub screens: Vec<Screen>,
    /// The objects drawn smaller (the others are as they're placed).
    pub shrunk: Vec<(Id, Shrunk)>,
    /// How much later than its file has it each source's picture was shown (µs; before nought: sooner,
    /// as each file rounds to the frame grid by itself).
    pub late: Vec<(Id, i32)>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum What {
    Name(Id),
    View(Rect),
    /// (none drawn: `None`)
    Pointer(Option<Pointer>),
    Shrunk(Shrunk),
    Late(i32),
    /// Where a source is on the desktop (display points).
    Frame(Rect),
}

fn encode(index: u16, at: Duration, what: What) -> [u8; RECORD] {
    let mut b = [0u8; RECORD];
    let mut small = 0u8;
    let mut extra = 0u32;
    let mut v = [0f32; 4];
    let kind = match what {
        What::Name(_) => 1,
        What::View(r) => {
            v = [r.0, r.1, r.2, r.3];
            2
        }
        What::Pointer(p) => {
            if let Some(p) = p {
                v = [p.at.0, p.at.1, p.opacity, p.tilt];
                (small, extra) = (p.shape, 1 + p.picture.map_or(0, |n| n as u32 + 1));
            }
            3
        }
        What::Shrunk(s) => {
            v = [s.by, s.about.0, s.about.1, 0.0];
            4
        }
        What::Late(us) => {
            extra = us as u32;
            5
        }
        What::Frame(r) => {
            v = [r.0, r.1, r.2, r.3];
            6
        }
    };
    b[0] = kind;
    b[1] = small;
    b[2..4].copy_from_slice(&index.to_le_bytes());
    b[4..8].copy_from_slice(&extra.to_le_bytes());
    b[8..16].copy_from_slice(&(at.as_micros() as u64).to_le_bytes());
    match what {
        What::Name(id) => b[16..32].copy_from_slice(id.0.as_bytes()),
        _ => v.iter().enumerate().for_each(|(i, v)| b[16 + i * 4..20 + i * 4].copy_from_slice(&v.to_le_bytes())),
    }
    b
}

fn decode(b: &[u8; RECORD]) -> Option<(u16, u64, What)> {
    let index = u16::from_le_bytes([b[2], b[3]]);
    let extra = u32::from_le_bytes([b[4], b[5], b[6], b[7]]);
    let at = u64::from_le_bytes(b[8..16].try_into().ok()?);
    let f = |i: usize| f32::from_le_bytes([b[16 + i * 4], b[17 + i * 4], b[18 + i * 4], b[19 + i * 4]]);
    let what = match b[0] {
        1 => What::Name(Id(uuid::Uuid::from_bytes(b[16..32].try_into().ok()?))),
        2 => What::View((f(0), f(1), f(2), f(3))),
        3 if extra == 0 => What::Pointer(None),
        3 => What::Pointer(Some(Pointer {
            at: (f(0), f(1)),
            opacity: f(2),
            tilt: f(3),
            shape: b[1],
            picture: extra.checked_sub(2).map(|n| n as u16),
        })),
        4 => What::Shrunk(Shrunk { by: f(0), about: (f(1), f(2)) }),
        5 => What::Late(extra as i32),
        6 => What::Frame((f(0), f(1), f(2), f(3))),
        _ => return None,
    };
    Some((index, at, what))
}

fn near(a: f32, b: f32, by: f32) -> bool {
    (a - b).abs() <= by
}

fn same_rect(a: Rect, b: Rect, by: f32) -> bool {
    near(a.0, b.0, by) && near(a.1, b.1, by) && near(a.2, b.2, by) && near(a.3, b.3, by)
}

fn same(a: &What, b: &What) -> bool {
    match (a, b) {
        // (all of it is said exactly: nothing's zoomed any more)
        (What::View(a), What::View(b)) => (*a == WHOLE) == (*b == WHOLE) && same_rect(*a, *b, SAME_PLACE),
        (What::Pointer(Some(a)), What::Pointer(Some(b))) => {
            // (a hidden pointer that moves shows nothing)
            let hidden = a.opacity <= SAME_FADE && b.opacity <= SAME_FADE;
            hidden
                || (a.shape, a.picture) == (b.shape, b.picture)
                    && near(a.at.0, b.at.0, SAME_PLACE)
                    && near(a.at.1, b.at.1, SAME_PLACE)
                    && near(a.opacity, b.opacity, SAME_FADE)
                    && near(a.tilt, b.tilt, 0.01)
        }
        (What::Shrunk(a), What::Shrunk(b)) => {
            (a.by == 1.0) == (b.by == 1.0)
                && near(a.by, b.by, SAME_PLACE)
                && (a.by == 1.0 || near(a.about.0, b.about.0, SAME_PLACE) && near(a.about.1, b.about.1, SAME_PLACE))
        }
        (What::Frame(a), What::Frame(b)) => same_rect(*a, *b, 0.01),
        (a, b) => a == b,
    }
}

/// Writes a take's `views.bin` as it goes: each frame of the show, only what changed since the one
/// before.
pub struct Writer {
    out: BufWriter<File>,
    index: HashMap<Id, u16>,
    /// What was last written of each (its index, the record's kind).
    last: HashMap<(u16, u8), What>,
    /// The objects drawn smaller in the last frame.
    shrunk: Vec<Id>,
    at: Duration,
}

impl Writer {
    pub fn create(path: &Path) -> io::Result<Writer> {
        let mut f = OpenOptions::new().create(true).truncate(true).write(true).open(path)?;
        f.write_all(MAGIC)?;
        f.write_all(&VERSION.to_le_bytes())?;
        f.write_all(&0u32.to_le_bytes())?;
        Ok(Writer {
            out: BufWriter::new(f),
            index: HashMap::new(),
            last: HashMap::new(),
            shrunk: Vec::new(),
            at: Duration::ZERO,
        })
    }

    fn note(&mut self, id: Id, at: Duration, what: What) -> io::Result<()> {
        // (never back in time: a reader looks them up by it)
        let at = self.at.max(at);
        let index = match self.index.get(&id) {
            Some(i) => *i,
            None => {
                let i = self.index.len().min(u16::MAX as usize) as u16;
                self.out.write_all(&encode(i, at, What::Name(id)))?;
                self.index.insert(id, i);
                i
            }
        };
        let record = encode(index, at, what);
        let key = (index, record[0]);
        if self.last.get(&key).is_some_and(|was| same(was, &what)) {
            return Ok(());
        }
        self.last.insert(key, what);
        self.at = at;
        self.out.write_all(&record)
    }

    /// The show's frame shown at `at` (the files' clock).
    pub fn frame(&mut self, at: Duration, frame: &Frame) -> io::Result<()> {
        // (looked up by the millisecond a frame begins in)
        let begins = Duration::from_millis(at.as_millis() as u64);
        for (source, late) in &frame.late {
            self.note(*source, begins, What::Late(*late))?;
        }
        for s in &frame.screens {
            self.note(s.object, at, What::View(s.view))?;
            self.note(s.object, at, What::Pointer(s.pointer))?;
        }
        for (object, s) in &frame.shrunk {
            self.note(*object, at, What::Shrunk(*s))?;
        }
        let back: Vec<Id> =
            self.shrunk.iter().filter(|o| !frame.shrunk.iter().any(|(id, _)| id == *o)).copied().collect();
        for object in back {
            self.note(object, at, What::Shrunk(Shrunk { by: 1.0, about: (0.0, 0.0) }))?;
        }
        self.shrunk = frame.shrunk.iter().map(|(id, _)| *id).collect();
        Ok(())
    }

    /// `source` is there on the desktop (display points) from `at` on.
    pub fn place(&mut self, source: Id, at: Duration, frame: Rect) -> io::Result<()> {
        self.note(source, at, What::Frame(frame))
    }

    /// To disk (call about once a second).
    pub fn flush(&mut self) -> io::Result<()> {
        self.out.flush()?;
        self.out.get_ref().sync_data()
    }
}

/// One thing over time: each value and from when it holds (µs), in time order.
#[derive(Debug, Clone, PartialEq)]
pub struct Track<T>(pub Vec<(u64, T)>);

impl<T> Default for Track<T> {
    fn default() -> Self {
        Track(Vec::new())
    }
}

impl<T: Copy> Track<T> {
    /// The value at `us` (`None` before the first).
    pub fn at(&self, us: u64) -> Option<T> {
        let i = self.0.partition_point(|(t, _)| *t <= us);
        i.checked_sub(1).map(|i| self.0[i].1)
    }

    /// The value at `us`, the first one before it.
    pub fn held(&self, us: u64) -> Option<T> {
        self.at(us).or_else(|| self.0.first().map(|f| f.1))
    }
}

/// What a take keeps of one object, or of one source.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Kept {
    pub views: Track<Rect>,
    pub pointers: Track<Option<Pointer>>,
    pub shrunk: Track<Shrunk>,
    pub late: Track<i32>,
    pub frames: Track<Rect>,
}

/// A whole `views.bin`, by object and source.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Views {
    pub of: HashMap<Id, Kept>,
}

impl Views {
    pub fn read(path: &Path) -> io::Result<Views> {
        let mut bytes = Vec::new();
        File::open(path)?.read_to_end(&mut bytes)?;
        if bytes.len() < HEADER || &bytes[..8] != MAGIC {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "not a take's views"));
        }
        let mut names: HashMap<u16, Id> = HashMap::new();
        let mut of: HashMap<Id, Kept> = HashMap::new();
        // whole records only: a torn last one (a crash mid-write) is dropped
        for (index, at, what) in bytes[HEADER..].as_chunks::<RECORD>().0.iter().filter_map(decode) {
            if let What::Name(id) = what {
                names.insert(index, id);
                continue;
            }
            let Some(kept) = names.get(&index).map(|id| of.entry(*id).or_default()) else { continue };
            match what {
                What::View(v) => kept.views.0.push((at, v)),
                What::Pointer(p) => kept.pointers.0.push((at, p)),
                What::Shrunk(s) => kept.shrunk.0.push((at, s)),
                What::Late(us) => kept.late.0.push((at, us)),
                What::Frame(f) => kept.frames.0.push((at, f)),
                What::Name(_) => {}
            }
        }
        Ok(Views { of })
    }

    pub fn get(&self, id: Id) -> Option<&Kept> {
        self.of.get(&id)
    }
}
