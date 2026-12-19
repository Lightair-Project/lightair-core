//! How long to wait before connecting again: 0.5, 1, 2, 4, 8 s, then every 8 s, or when the
//! person chose the wait between tries, that wait growing by half each time up to four times it;
//! back to the first wait once a connection has lasted a minute.

use std::time::{Duration, Instant};

const WAITS_MS: [u64; 5] = [500, 1000, 2000, 4000, 8000];
const STEADY: Duration = Duration::from_secs(60);

#[derive(Debug, Default)]
pub struct Backoff {
    step: usize,
    connected_at: Option<Instant>,
}

impl Backoff {
    /// A connection is up.
    pub fn connected(&mut self, now: Instant) {
        self.connected_at = Some(now);
    }

    /// The wait before the next attempt (a connection, if there was one, has just ended).
    pub fn next(&mut self, now: Instant) -> Duration {
        self.next_from(now, None)
    }

    /// [`Backoff::next`] starting from `first` (the wait between tries the person chose; `None`
    /// or zero: the default steps): `first`, then half as long again each time, up to four times
    /// `first`.
    pub fn next_from(&mut self, now: Instant, first: Option<Duration>) -> Duration {
        if self.connected_at.take().is_some_and(|t| now.duration_since(t) >= STEADY) {
            self.step = 0;
        }
        let step = self.step;
        self.step += 1;
        match first.filter(|d| !d.is_zero()) {
            Some(first) => first.mul_f64(1.5f64.powi(step.min(4) as i32)).min(first * 4),
            None => Duration::from_millis(WAITS_MS[step.min(WAITS_MS.len() - 1)]),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waits_double_to_8_s_and_start_again_after_a_steady_minute() {
        let t = Instant::now();
        let mut b = Backoff::default();
        let waits: Vec<u64> = (0..7).map(|_| b.next(t).as_millis() as u64).collect();
        assert_eq!(waits, [500, 1000, 2000, 4000, 8000, 8000, 8000]);
        // a short connection doesn't reset it
        b.connected(t);
        assert_eq!(b.next(t + Duration::from_secs(5)).as_millis(), 8000);
        b.connected(t);
        assert_eq!(b.next(t + Duration::from_secs(61)).as_millis(), 500);
    }
}
