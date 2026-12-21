//! A guest's picture and sound played together. Their browser stamps each stream's RTP with its
//! own clock, and its RTCP sender reports say which wall-clock moment (NTP) a stream's RTP time
//! stands for: through them every picture and every block of sound has a capture time on the
//! guest's one clock. That clock is mapped onto this computer's by the quickest the sound has
//! come through (the smallest arrival minus capture over the last half minute, so the two clocks
//! drifting apart is followed), and everything is played at its capture time there plus one
//! small fixed delay that absorbs the picture coming later than the sound: whichever is early is
//! held, the sound by the mixer (it holds stamped sound a set time after its stamp), the picture
//! here until it's due.
//!
//! The delay is what the picture needs, no more (most pictures come in time; a late one is shown
//! late rather than the sound held longer), as the last few seconds' pictures say. It's set once
//! the first pictures have come, then moves slowly (up to 4 ms a second up, 1 down, slower than
//! the mixer may move the sound, so the two never part on the way), within [`MOST_DELAY`]. The
//! sound a guest hears back goes through the same mixer, so this delay is the conversation's
//! price for a picture in step: kept to what the picture needs, and bounded.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use rtc::interceptor::{Interceptor, Packet, StreamInfo, TaggedPacket};
use rtc::rtcp::sender_report::SenderReport;
use rtc::sansio::Protocol;

/// The most the picture may hold the sound back.
pub const MOST_DELAY: Duration = Duration::from_millis(250);
/// What decoding a picture takes after it's handed over (it's handed over this much early).
pub(crate) const DECODE_LEAD: Duration = Duration::from_millis(8);
/// A software decoder's (VP8).
pub(crate) const DECODE_LEAD_VP8: Duration = Duration::from_millis(15);
/// Pictures looked at for the delay (about five seconds).
const WINDOW: usize = 150;
/// The share of pictures that must come in time.
const IN_TIME: f64 = 0.95;
/// How fast the delay may move, seconds a second: up, down.
const RISE: f64 = 0.004;
const FALL: f64 = 0.001;
/// How fast the clocks' offset may move once set (seconds a second).
const OFFSET_SLEW: f64 = 0.002;
/// The offset's minimum is kept per this long, over this many spans.
const SPAN: Duration = Duration::from_secs(2);
const SPANS: usize = 16;

/// A sender report: the stream's RTP time `rtp` is `ntp` (seconds) on the guest's clock.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Report {
    ntp: f64,
    rtp: u32,
}

/// The sender reports a connection has had, by SSRC (the newest of each).
pub(crate) type Reports = Arc<Mutex<HashMap<u32, Report>>>;

/// Keeps every sender report that comes in, for [`Clock`]; passes everything through.
pub(crate) struct ReportTaker {
    reports: Reports,
    read: VecDeque<TaggedPacket>,
    write: VecDeque<TaggedPacket>,
}

impl ReportTaker {
    pub fn new(reports: Reports) -> ReportTaker {
        ReportTaker { reports, read: VecDeque::new(), write: VecDeque::new() }
    }
}

impl Protocol<TaggedPacket, TaggedPacket, ()> for ReportTaker {
    type Rout = TaggedPacket;
    type Wout = TaggedPacket;
    type Eout = ();
    type Error = rtc::shared::error::Error;
    type Time = Instant;

    fn handle_read(&mut self, msg: TaggedPacket) -> Result<(), Self::Error> {
        if let Packet::Rtcp(packets) = &msg.message.packet {
            for p in packets {
                if let Some(sr) = p.as_any().downcast_ref::<SenderReport>() {
                    // NTP: seconds since 1900 in the high half, the fraction in the low
                    let ntp = (sr.ntp_time >> 32) as f64 + (sr.ntp_time & 0xffff_ffff) as f64 / 4_294_967_296.0;
                    self.reports.lock().insert(sr.ssrc, Report { ntp, rtp: sr.rtp_time });
                }
            }
        }
        self.read.push_back(msg);
        Ok(())
    }

    fn poll_read(&mut self) -> Option<Self::Rout> {
        self.read.pop_front()
    }

    fn handle_write(&mut self, msg: TaggedPacket) -> Result<(), Self::Error> {
        self.write.push_back(msg);
        Ok(())
    }

    fn poll_write(&mut self) -> Option<Self::Wout> {
        self.write.pop_front()
    }
}

impl Interceptor for ReportTaker {
    fn bind_local_stream(&mut self, _info: &StreamInfo) {}
    fn unbind_local_stream(&mut self, _info: &StreamInfo) {}
    fn bind_remote_stream(&mut self, _info: &StreamInfo) {}
    fn unbind_remote_stream(&mut self, _info: &StreamInfo) {}
}

/// One connection's clock: capture times on the guest's clock, mapped to when to play here.
pub(crate) struct Clock {
    reports: Reports,
    inner: Mutex<Inner>,
}

struct Inner {
    /// What this computer's times are measured from (seconds after it).
    base: Instant,
    /// This computer's time minus the guest's clock for the quickest sound lately (seconds),
    /// as followed (moved at a bounded pace once set).
    offset: Option<f64>,
    /// The smallest per span, newest last, and the span being measured (its start, its least).
    minima: VecDeque<f64>,
    span: Option<(Instant, f64)>,
    last_moved: Instant,
    /// The playout delay (seconds), and whether it was set from the first pictures yet.
    delay: f64,
    settled: bool,
    /// How late the last pictures were against their capture time mapped here (seconds).
    lateness: VecDeque<f64>,
    target: f64,
}

impl Clock {
    pub fn new(reports: Reports) -> Clock {
        let now = Instant::now();
        Clock {
            reports,
            inner: Mutex::new(Inner {
                base: now,
                offset: None,
                minima: VecDeque::new(),
                span: None,
                last_moved: now,
                delay: 0.06,
                settled: false,
                lateness: VecDeque::new(),
                target: 0.06,
            }),
        }
    }

    /// The guest's clock (seconds) at RTP time `rtp` of stream `ssrc` (at `rate` a second), once
    /// that stream's sender report has come.
    fn sender_time(&self, ssrc: u32, rtp: u32, rate: u32) -> Option<f64> {
        let r = *self.reports.lock().get(&ssrc)?;
        Some(r.ntp + rtp.wrapping_sub(r.rtp) as i32 as f64 / rate as f64)
    }

    /// Sound of `ssrc` starting at RTP time `rtp` (48 kHz) arrived at `at`: when its first frame
    /// is to be played here (its stamp for the mixer). `None` until the stream's sender report.
    pub fn sound(&self, ssrc: u32, rtp: u32, at: Instant) -> Option<Instant> {
        let sent = self.sender_time(ssrc, rtp, 48_000)?;
        let mut c = self.inner.lock();
        let here = at.duration_since(c.base).as_secs_f64();
        c.observe(here - sent, at);
        Some(c.play_at(sent))
    }

    /// A picture of `ssrc` with RTP time `rtp` (90 kHz), whole at `at`: when it's to be shown.
    /// `None` until both the stream's sender report and some sound have come.
    pub fn picture(&self, ssrc: u32, rtp: u32, at: Instant) -> Option<Instant> {
        let sent = self.sender_time(ssrc, rtp, 90_000)?;
        let mut c = self.inner.lock();
        let offset = c.offset?;
        let here = at.duration_since(c.base).as_secs_f64();
        c.late(here - (sent + offset));
        Some(c.play_at(sent))
    }

    /// The playout delay now (for the host's view and the logs).
    pub fn delay(&self) -> Duration {
        Duration::from_secs_f64(self.inner.lock().delay)
    }
}

impl Inner {
    fn play_at(&self, sent: f64) -> Instant {
        let t = sent + self.offset.unwrap_or(0.0) + self.delay;
        if t <= 0.0 { self.base } else { self.base + Duration::from_secs_f64(t) }
    }

    /// One block of sound's arrival minus its capture (`d`, seconds): the quickest lately is the
    /// clocks' offset.
    fn observe(&mut self, d: f64, now: Instant) {
        match &mut self.span {
            Some((start, least)) if now.duration_since(*start) < SPAN => *least = least.min(d),
            _ => {
                if let Some((_, least)) = self.span.take() {
                    self.minima.push_back(least);
                    if self.minima.len() > SPANS {
                        self.minima.pop_front();
                    }
                }
                self.span = Some((now, d));
            }
        }
        let least = self.minima.iter().copied().chain(self.span.map(|s| s.1)).fold(f64::INFINITY, f64::min);
        let dt = now.duration_since(self.last_moved).as_secs_f64();
        self.last_moved = now;
        self.offset = Some(match self.offset {
            // the first: taken as it is (nothing plays yet)
            None => least,
            Some(o) => {
                let most = OFFSET_SLEW * dt;
                o + (least - o).clamp(-most, most)
            }
        });
        self.slew(dt);
    }

    /// A picture `late` seconds after its capture mapped here (before any delay).
    fn late(&mut self, late: f64) {
        self.lateness.push_back(late);
        if self.lateness.len() > WINDOW {
            self.lateness.pop_front();
        }
        let mut sorted: Vec<f64> = self.lateness.iter().copied().collect();
        sorted.sort_by(f64::total_cmp);
        let at = ((sorted.len() as f64 * IN_TIME).ceil() as usize).clamp(1, sorted.len()) - 1;
        let lead = DECODE_LEAD.as_secs_f64();
        self.target = (sorted[at] + lead).clamp(0.0, MOST_DELAY.as_secs_f64());
        // the first second's pictures set it at once (the call has only just begun)
        if !self.settled && self.lateness.len() >= 30 {
            self.settled = true;
            self.delay = self.target;
            tracing::info!(
                ms = (self.delay * 1000.0).round(),
                "guests: a guest's picture and sound are played together"
            );
        }
    }

    /// The delay moved toward its target, no faster than the mixer moves the sound.
    fn slew(&mut self, dt: f64) {
        if !self.settled {
            return;
        }
        let d = self.target - self.delay;
        self.delay += if d > 0.0 { d.min(RISE * dt) } else { d.max(-FALL * dt) };
    }
}

#[cfg(test)]
#[path = "tests/sync.rs"]
mod tests;
