//! Who goes first on a media engine that can't take everything: what's live, then the finished
//! video, then a raw recording's parts. The engine is made up: it encodes so many pictures a tick,
//! in the order they came. Times are given.

use std::collections::VecDeque;
use std::sync::Arc;

use lightair_encode::share::{Rank, Seat, Share};

const HD: u64 = 1920 * 1080;
const FPS: i64 = 60;

/// The program clock's time of picture `slot`.
fn at(slot: i64) -> i64 {
    1_000_000_000 + slot * 1_000_000_000 / FPS
}

/// `seat`'s encoder is given `n` pictures that haven't come out.
fn waits(seat: &Seat, n: usize) {
    (0..n).for_each(|_| seat.fed());
}

/// A media engine that encodes `each` pictures a tick, whoever's they are.
#[derive(Default)]
struct Engine {
    queue: VecDeque<Arc<Seat>>,
}

impl Engine {
    /// A tick of the canvas: each of `seats` that may gives its picture, then the engine works. Who gave one.
    fn tick(&mut self, share: &Share, seats: &[Arc<Seat>], slot: i64, each: usize) -> Vec<bool> {
        let gave: Vec<bool> = seats.iter().map(|s| share.goes(s, slot, at(slot))).collect();
        for (seat, _) in seats.iter().zip(&gave).filter(|(_, g)| **g) {
            seat.fed();
            self.queue.push_back(seat.clone());
        }
        (0..each).filter_map(|_| self.queue.pop_front()).for_each(|s| s.came());
        gave
    }
}

#[test]
fn whats_live_is_never_held_back_even_as_a_recordings_encoder() {
    let share = Share::new();
    let live = share.sit(Rank::Live, HD, 0);
    // a recording's encoder a stream takes its pictures from too
    let shared = share.sit(Rank::Video, HD, 0);
    shared.raise(Rank::Live);
    let part = share.sit(Rank::Part, HD, 0);
    [&live, &shared, &part].iter().for_each(|s| waits(s, 100));
    assert!((0..600).all(|n| share.goes(&live, n, at(n)) && share.goes(&shared, n, at(n))));
}

#[test]
fn the_parts_give_way_to_the_stream_first_and_the_finished_video_only_when_its_far_behind() {
    let share = Share::new();
    // (an encoder that always holds three pictures isn't behind with those)
    let live = share.sit(Rank::Live, HD, 3);
    let video = share.sit(Rank::Video, HD, 0);
    let part = share.sit(Rank::Part, HD, 0);
    let goes = |n| (share.goes(&video, n, at(n)), share.goes(&part, n, at(n)));
    waits(&live, 3);
    assert_eq!(goes(0), (true, true), "the stream keeps up");
    waits(&live, 5);
    assert_eq!(goes(1), (true, false), "a little behind");
    waits(&live, 20);
    assert_eq!(goes(2), (false, false), "far behind");
    (0..25).for_each(|_| live.came());
    assert_eq!(goes(3), (true, true), "caught up again");
}

#[test]
fn with_too_much_to_encode_the_stream_loses_nothing_and_the_parts_settle_at_an_even_rate_in_turn() {
    let share = Share::new();
    let seats = [Rank::Live, Rank::Part, Rank::Part].map(|r| share.sit(r, HD, 0));
    let mut engine = Engine::default();
    // room for two pictures a tick, with three to encode
    let gave: Vec<Vec<bool>> = (0..8 * FPS).map(|n| engine.tick(&share, &seats, n, 2)).collect();
    assert!(gave.iter().all(|g| g[0]), "every picture of the stream");
    // (once settled)
    let late = &gave[4 * FPS as usize..];
    for part in [1, 2] {
        let slots: Vec<usize> = (0..late.len()).filter(|n| late[*n][part]).collect();
        let gaps: Vec<usize> = slots.windows(2).map(|w| w[1] - w[0]).collect();
        assert!(gaps[0] > 1 && gaps.iter().all(|g| *g == gaps[0]), "part {part}, apart by {gaps:?}");
    }
    assert!(late.iter().all(|g| !(g[1] && g[2])), "the parts take turns");
}

#[test]
fn the_parts_get_all_their_pictures_again_once_theres_room() {
    let share = Share::new();
    let seats = [Rank::Live, Rank::Part, Rank::Part].map(|r| share.sit(r, HD, 0));
    let mut engine = Engine::default();
    let mut n = 0;
    let mut run = |s: i64, each: usize| -> Vec<Vec<bool>> {
        let to = n + s * FPS;
        let gave = (n..to).map(|n| engine.tick(&share, &seats, n, each)).collect();
        n = to;
        gave
    };
    assert!(run(8, 2).last_chunk::<60>().unwrap().iter().any(|g| !(g[1] && g[2])), "too much at first");
    // what moved on the screens stands still: the engine keeps up
    let gave = run(120, 8);
    assert!(gave.last_chunk::<60>().unwrap().iter().all(|g| g[1] && g[2]));
}
