//! One media engine for everything that encodes: who goes first when it can't take it all.
//!
//! A media engine encodes one picture at a time, whoever asked. Given more than it can do, it
//! leaves every encoder short alike, a live stream as much as a file kept for editing. So every
//! encoder has a [`Seat`] with a [`Rank`], and a picture is encoded only when nothing that goes
//! before it is waiting:
//!
//! - what's live is never held back;
//! - a finished video gives way only when what's live is far behind;
//! - the parts of a raw recording give way first, at once, then settle at an even, lower rate
//!   (every second picture, every third…) rather than losing some here and some there. Now and then
//!   the higher rate is tried again: a screen that moved may stand still.

use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};

/// Who goes first: the smaller, the earlier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u8)]
pub enum Rank {
    /// Someone is watching it now.
    Live = 0,
    /// A finished video being recorded.
    Video = 1,
    /// A raw recording's part.
    Part = 2,
}

/// Pictures in an encoder, past what it always holds, from which it counts as waiting.
const WAITING: u64 = 4;
/// The same for what's live before a finished video gives way too.
const FAR_BEHIND: u64 = 8;
/// Parts keep at least one picture in this many.
const MOST: u32 = 4;
/// This many pictures held back within [`WINDOW_NS`], twice within [`LASTS_NS`], and the parts' rate goes
/// down a step.
const HELD: u32 = 4;
const WINDOW_NS: i64 = 500_000_000;
/// Too much to encode shows again at once. Pictures held back once in some seconds are only the engine
/// catching its breath (a keyframe in every encoder together, one just opened): the rate stays.
const LASTS_NS: i64 = 1_500_000_000;
/// After a step nothing counts for this long: what's in the encoders comes out first.
const DRAIN_NS: i64 = 400_000_000;
/// An encoder's first pictures take long to come out: nothing counts for this long.
const STARTS_NS: i64 = 1_000_000_000;
/// How long a lower rate is kept before the higher one is tried; doubled each time it was too much.
const TRY_AGAIN_NS: i64 = 10_000_000_000;
const TRY_AT_MOST_NS: i64 = 160_000_000_000;

#[derive(Debug)]
struct Pace {
    /// Parts keep one picture in this many.
    step: u32,
    since: i64,
    /// Pictures held back since `window`.
    held: u32,
    window: i64,
    /// When too many were held back last, without a step for it.
    trouble: i64,
    patience: i64,
}

impl Default for Pace {
    fn default() -> Self {
        Pace { step: 1, since: 0, held: 0, window: 0, trouble: 0, patience: TRY_AGAIN_NS }
    }
}

/// The media engine's encoders, together.
#[derive(Debug, Default)]
pub struct Share {
    seats: Mutex<Vec<Weak<Seat>>>,
    pace: Mutex<Pace>,
}

/// One encoder's place.
#[derive(Debug)]
pub struct Seat {
    rank: AtomicU8,
    fed: AtomicU64,
    came: AtomicU64,
    /// Pictures the encoder always holds (B-frames; a pipeline).
    holds: u64,
    /// Which of the pictures a lower rate keeps, so the parts take turns.
    turn: u32,
    /// It has only one picture in this many of the program's anyway.
    every: AtomicU32,
    /// How large its pictures are.
    pixels: u64,
    left: AtomicBool,
    /// When its first picture was asked about (0: none was).
    began: AtomicI64,
    /// Pictures held back for others, in all.
    held: AtomicU64,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Seat {
    /// A picture was given to the encoder.
    pub fn fed(&self) {
        self.fed.fetch_add(1, Ordering::AcqRel);
    }

    /// One came out of it, or it dropped or refused one.
    pub fn came(&self) {
        self.came.fetch_add(1, Ordering::AcqRel);
    }

    /// Used by something that goes earlier too (an encoder shared by a recording and a stream).
    pub fn raise(&self, rank: Rank) {
        self.rank.fetch_min(rank as u8, Ordering::AcqRel);
    }

    /// Its pictures come once in `n` of the program's (one every 33 ms beside a program of 60 a second:
    /// 2). A lower rate for the parts counts that: at every second picture it keeps all of its own.
    pub fn comes_every(&self, n: u32) {
        self.every.store(n.max(1), Ordering::Release);
    }

    pub fn rank(&self) -> Rank {
        match self.rank.load(Ordering::Acquire) {
            0 => Rank::Live,
            1 => Rank::Video,
            _ => Rank::Part,
        }
    }

    /// Pictures held back so far for what goes before it.
    pub fn held_back(&self) -> u64 {
        self.held.load(Ordering::Relaxed)
    }

    /// Pictures waiting in the encoder past what it always holds.
    fn waiting(&self) -> u64 {
        let inside = self.fed.load(Ordering::Acquire).saturating_sub(self.came.load(Ordering::Acquire));
        inside.saturating_sub(self.holds)
    }
}

impl Share {
    pub const fn new() -> Share {
        Share {
            seats: Mutex::new(Vec::new()),
            pace: Mutex::new(Pace { step: 1, since: 0, held: 0, window: 0, trouble: 0, patience: TRY_AGAIN_NS }),
        }
    }

    /// A place for an encoder of pictures of this many `pixels` that always `holds` this many of them.
    pub fn sit(&self, rank: Rank, pixels: u64, holds: u64) -> Arc<Seat> {
        let mut seats = lock(&self.seats);
        seats.retain(|s| s.strong_count() > 0);
        // (the parts take turns: the lighter half is where the next one goes)
        let mut load = [0u64; 2];
        for s in seats.iter().filter_map(Weak::upgrade).filter(|s| s.rank() == Rank::Part) {
            load[s.turn as usize % 2] += s.pixels;
        }
        let turn = u32::from(load[1] < load[0]);
        let seat = Arc::new(Seat {
            rank: AtomicU8::new(rank as u8),
            fed: AtomicU64::new(0),
            came: AtomicU64::new(0),
            holds,
            turn,
            every: AtomicU32::new(1),
            pixels,
            left: AtomicBool::new(false),
            began: AtomicI64::new(0),
            held: AtomicU64::new(0),
        });
        seats.push(Arc::downgrade(&seat));
        seat
    }

    /// `seat`'s encoder ended, or isn't on the media engine after all: the parts may have room for all their pictures again.
    pub fn leave(&self, seat: &Seat) {
        if !seat.left.swap(true, Ordering::AcqRel) {
            *lock(&self.pace) = Pace::default();
        }
    }

    /// The parts keep one picture in this many now.
    pub fn step(&self) -> u32 {
        lock(&self.pace).step
    }

    /// Whether `seat` encodes its picture number `slot` (counted at its own rate) at `now_ns`.
    pub fn goes(&self, seat: &Seat, slot: i64, now_ns: i64) -> bool {
        let rank = seat.rank();
        if rank == Rank::Live || seat.left.load(Ordering::Acquire) {
            return true;
        }
        let behind = |than: u64, before: Rank| {
            lock(&self.seats)
                .iter()
                .filter_map(Weak::upgrade)
                .any(|s| !s.left.load(Ordering::Acquire) && s.rank() < before && s.waiting() >= than)
        };
        if rank == Rank::Video {
            let held = behind(FAR_BEHIND, Rank::Video);
            if held {
                seat.held.fetch_add(1, Ordering::Relaxed);
            }
            return !held;
        }
        let _ = seat.began.compare_exchange(0, now_ns, Ordering::AcqRel, Ordering::Acquire);
        let mut pace = lock(&self.pace);
        if pace.step > 1 && now_ns - pace.since > pace.patience {
            *pace = Pace { step: pace.step - 1, since: now_ns, window: now_ns, ..*pace };
        }
        let step = pace.step;
        let keeps = step.div_ceil(seat.every.load(Ordering::Acquire));
        if (slot + i64::from(seat.turn)).rem_euclid(i64::from(keeps)) != 0 {
            return false;
        }
        drop(pace);
        if seat.waiting() < WAITING && !behind(WAITING, Rank::Part) {
            return true;
        }
        seat.held.fetch_add(1, Ordering::Relaxed);
        if now_ns - seat.began.load(Ordering::Acquire) < STARTS_NS {
            return false;
        }
        let mut pace = lock(&self.pace);
        if pace.since > 0 && now_ns - pace.since < DRAIN_NS {
            return false;
        }
        if now_ns - pace.window > WINDOW_NS {
            (pace.window, pace.held) = (now_ns, 0);
        }
        pace.held += 1;
        if pace.held >= HELD && pace.step < MOST {
            let again = pace.trouble > 0 && now_ns - pace.trouble < LASTS_NS;
            if !again {
                (pace.trouble, pace.window, pace.held) = (now_ns, now_ns, 0);
                return false;
            }
            // (too much soon after it was tried: longer before the next try)
            let patience = if pace.step == step && now_ns - pace.since < TRY_AGAIN_NS && pace.since > 0 {
                (pace.patience * 2).min(TRY_AT_MOST_NS)
            } else {
                pace.patience
            };
            *pace = Pace { step: pace.step + 1, since: now_ns, held: 0, window: now_ns, trouble: 0, patience };
        }
        false
    }
}
