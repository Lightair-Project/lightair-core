//! TSL UMD 5.0 tally (the protocol's published specification): tells multiviewer displays and
//! tally lights which displays are on air (red) and cued (green). One packet holds a screen's
//! displays, each with its index, its two lamps, a brightness and a 16-character name. Over UDP
//! one datagram per packet; over TCP each packet is framed with DLE/STX and DLE-stuffed.
//!
//! [`Tsl`] keeps the last list it was given, sends when it changes and again every second (a
//! display that missed one catches up), and says whether the far end can be reached.

use std::io::Write;
use std::net::{TcpStream, ToSocketAddrs, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex};

/// The usual TSL 5 port.
pub const DEFAULT_PORT: u16 = 8900;

const DLE: u8 = 0xFE;
const STX: u8 = 0x02;
/// Displays in one packet (a packet is at most 2048 bytes: 22 each).
const PER_PACKET: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Display {
    /// The display's index (0 to 65534).
    pub index: u16,
    pub name: String,
    /// On air: red.
    pub program: bool,
    /// Cued: green.
    pub preview: bool,
}

/// The lamp colour bits of a display: off 0, red 1, green 2, amber 3.
fn lamp(d: &Display) -> u16 {
    if d.program {
        1
    } else if d.preview {
        2
    } else {
        0
    }
}

/// The packets that tell `screen`'s `displays` (at most 64 in each).
pub fn packets(screen: u16, displays: &[Display]) -> Vec<Vec<u8>> {
    displays
        .chunks(PER_PACKET)
        .map(|chunk| {
            let mut body = vec![0u8, 0u8]; // VER 0, FLAGS: ASCII, display data
            body.extend_from_slice(&screen.to_le_bytes());
            for d in chunk {
                let text: Vec<u8> = d
                    .name
                    .chars()
                    .map(|c| if c.is_ascii() && !c.is_control() { c as u8 } else { b'?' })
                    .take(16)
                    .collect();
                let l = lamp(d);
                // right lamp, text lamp, left lamp, full brightness
                let control: u16 = l | (l << 2) | (l << 4) | (3 << 6);
                body.extend_from_slice(&d.index.to_le_bytes());
                body.extend_from_slice(&control.to_le_bytes());
                body.extend_from_slice(&(text.len() as u16).to_le_bytes());
                body.extend_from_slice(&text);
            }
            let mut p = (body.len() as u16).to_le_bytes().to_vec(); // PBC: the bytes after it
            p.extend(body);
            p
        })
        .collect()
}

/// A packet framed for TCP: DLE STX, then the packet with each DLE doubled.
pub fn framed(packet: &[u8]) -> Vec<u8> {
    let mut out = vec![DLE, STX];
    for b in packet {
        out.push(*b);
        if *b == DLE {
            out.push(DLE);
        }
    }
    out
}

/// Where tally goes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    pub host: String,
    pub port: u16,
    pub tcp: bool,
    pub screen: u16,
}

/// How sending is going.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    /// Starting, or nothing to send yet.
    Waiting,
    /// Sent to this many displays.
    Sending(usize),
    /// The far end can't be reached (tried again every 5 seconds).
    Unreachable,
}

struct State {
    displays: Vec<Display>,
    changed: bool,
    status: Status,
}

struct Inner {
    state: Mutex<State>,
    wake: Condvar,
    stop: AtomicBool,
}

pub struct Tsl {
    inner: Arc<Inner>,
    config: Config,
    thread: Option<std::thread::JoinHandle<()>>,
}

enum Link {
    Udp(UdpSocket),
    Tcp(TcpStream),
}

impl Link {
    fn open(c: &Config) -> std::io::Result<Link> {
        let addr =
            (c.host.as_str(), c.port).to_socket_addrs()?.next().ok_or_else(|| std::io::Error::other("no such host"))?;
        if c.tcp {
            let s = TcpStream::connect_timeout(&addr, Duration::from_secs(2))?;
            s.set_nodelay(true).ok();
            s.set_write_timeout(Some(Duration::from_secs(2))).ok();
            Ok(Link::Tcp(s))
        } else {
            let s = UdpSocket::bind(if addr.is_ipv4() { "0.0.0.0:0" } else { "[::]:0" })?;
            s.connect(addr)?;
            Ok(Link::Udp(s))
        }
    }

    fn send(&mut self, packet: &[u8]) -> std::io::Result<()> {
        match self {
            Link::Udp(s) => s.send(packet).map(|_| ()),
            Link::Tcp(s) => s.write_all(&framed(packet)),
        }
    }
}

impl Tsl {
    pub fn start(config: Config) -> Tsl {
        let inner = Arc::new(Inner {
            state: Mutex::new(State { displays: vec![], changed: false, status: Status::Waiting }),
            wake: Condvar::new(),
            stop: AtomicBool::new(false),
        });
        let (i, c) = (inner.clone(), config.clone());
        let thread = std::thread::Builder::new().name("lightair-tsl".into()).spawn(move || work(&i, &c)).ok();
        Tsl { inner, config, thread }
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    pub fn status(&self) -> Status {
        self.inner.state.lock().status
    }

    /// The displays as they are now (sent at once if they changed).
    pub fn set(&self, displays: Vec<Display>) {
        let mut s = self.inner.state.lock();
        if s.displays != displays {
            s.displays = displays;
            s.changed = true;
            self.inner.wake.notify_one();
        }
    }
}

fn work(inner: &Inner, config: &Config) {
    let mut link: Option<Link> = None;
    let mut last_try = Instant::now() - Duration::from_secs(60);
    while !inner.stop.load(Ordering::Relaxed) {
        let displays = {
            let mut s = inner.state.lock();
            if !s.changed {
                // a second's wait, or until the displays change
                inner.wake.wait_for(&mut s, Duration::from_secs(1));
            }
            s.changed = false;
            s.displays.clone()
        };
        if inner.stop.load(Ordering::Relaxed) {
            break;
        }
        if displays.is_empty() {
            continue;
        }
        if link.is_none() {
            if last_try.elapsed() < Duration::from_secs(5) {
                continue;
            }
            last_try = Instant::now();
            link = Link::open(config).ok();
        }
        let Some(l) = link.as_mut() else {
            inner.state.lock().status = Status::Unreachable;
            continue;
        };
        let sent = packets(config.screen, &displays).iter().try_for_each(|p| l.send(p));
        let mut s = inner.state.lock();
        match sent {
            Ok(()) => s.status = Status::Sending(displays.len()),
            Err(e) => {
                tracing::debug!(%e, "TSL tally send failed");
                s.status = Status::Unreachable;
                link = None;
            }
        }
    }
}

impl Drop for Tsl {
    fn drop(&mut self) {
        self.inner.stop.store(true, Ordering::Relaxed);
        self.inner.wake.notify_all();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}
