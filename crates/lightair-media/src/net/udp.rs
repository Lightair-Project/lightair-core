//! UDP in: an MPEG transport stream in datagrams (`udp://`), bare or wrapped in RTP (`rtp://`,
//! and found by itself in a `udp://` stream: RFC 3550 headers with payload type 33, RFC 2250).
//!
//! - `udp://@239.1.1.1:1234`, `udp://239.1.1.1:1234`: a multicast group, joined (IPv4 and
//!   IPv6), on the interface `localaddr` names when it's given;
//! - `udp://127.0.0.1:1234`, `udp://:1234`, `udp://@:1234`: datagrams to that address and port;
//! - `buffer_size` sets the socket's receive buffer (4 MB by default, as much as the system
//!   gives).
//!
//! RTP packets are put back in sequence order over a short window before their payload goes on.

use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, ToSocketAddrs, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use bytes::Bytes;
use socket2::{Domain, Protocol, Socket, Type};

use super::live::{self, LiveDemuxer, Pipe, PipeIn, STEP, Url, io_other, stopped};
use crate::Result;

#[derive(Clone)]
struct Target {
    addr: SocketAddr,
    /// The interface to join a group on.
    local: Option<IpAddr>,
    buffer: usize,
    rtp: bool,
}

impl Target {
    fn parse(location: &str) -> Result<Target> {
        let url = Url::parse(location)?;
        let port = url.port.ok_or_else(|| crate::Error::Invalid("a UDP address needs a port".into()))?;
        let host = url.host.trim_start_matches('@');
        let ip = if host.is_empty() {
            IpAddr::V4(Ipv4Addr::UNSPECIFIED)
        } else {
            match host.parse::<IpAddr>() {
                Ok(ip) => ip,
                Err(_) => (host, port)
                    .to_socket_addrs()?
                    .next()
                    .map(|a| a.ip())
                    .ok_or_else(|| io_other(format!("{host} wasn't found")))?,
            }
        };
        Ok(Target {
            addr: SocketAddr::new(ip, port),
            local: url.param("localaddr").and_then(|a| a.parse().ok()),
            buffer: url.param("buffer_size").and_then(|b| b.parse().ok()).unwrap_or(4 << 20),
            rtp: url.scheme == "rtp",
        })
    }

    fn bind(&self) -> Result<UdpSocket> {
        let ip = self.addr.ip();
        let domain = if ip.is_ipv4() { Domain::IPV4 } else { Domain::IPV6 };
        let s = Socket::new(domain, Type::DGRAM, Some(Protocol::UDP))?;
        s.set_reuse_address(true)?;
        #[cfg(unix)]
        if ip.is_multicast() {
            let _ = s.set_reuse_port(true);
        }
        if let Err(e) = s.set_recv_buffer_size(self.buffer) {
            tracing::debug!("UDP in: receive buffer of {} bytes refused: {e}", self.buffer);
        }
        let bind_ip = if ip.is_multicast() {
            // the group's port on every interface (Windows can't bind a group address)
            match ip {
                IpAddr::V4(_) => IpAddr::V4(Ipv4Addr::UNSPECIFIED),
                IpAddr::V6(_) => IpAddr::V6(Ipv6Addr::UNSPECIFIED),
            }
        } else {
            ip
        };
        s.bind(&SocketAddr::new(bind_ip, self.addr.port()).into())?;
        match ip {
            IpAddr::V4(g) if g.is_multicast() => {
                let iface = match self.local {
                    Some(IpAddr::V4(i)) => i,
                    _ => Ipv4Addr::UNSPECIFIED,
                };
                s.join_multicast_v4(&g, &iface)?;
            }
            IpAddr::V6(g) if g.is_multicast() => s.join_multicast_v6(&g, 0)?,
            _ => {}
        }
        let s: UdpSocket = s.into();
        s.set_read_timeout(Some(STEP))?;
        Ok(s)
    }
}

/// Opens a UDP or RTP input: a live demuxer that binds again whenever the stream goes quiet.
pub fn open(location: &str, stop: Arc<AtomicBool>) -> Result<LiveDemuxer> {
    let target = Target::parse(location)?;
    LiveDemuxer::open("UDP", Box::new(move |stop| connect(&target, stop)), stop)
}

fn connect(target: &Target, stop: &Arc<AtomicBool>) -> Result<Box<dyn crate::Demuxer>> {
    let socket = target.bind()?;
    let (tx, pipe) = Pipe::new(stop.clone());
    let stop2 = stop.clone();
    let rtp = target.rtp;
    std::thread::Builder::new().name("lightair-udp-in".into()).spawn(move || receive(socket, tx, rtp, &stop2))?;
    live::ts_session(pipe)
}

/// RTP packets held to put them back in order: at most this many.
const REORDER: usize = 32;

fn receive(socket: UdpSocket, tx: PipeIn, rtp_scheme: bool, stop: &AtomicBool) {
    let mut buf = vec![0u8; 65536];
    // whether the datagrams are RTP: from the scheme, else from the first datagram
    let mut rtp: Option<bool> = rtp_scheme.then_some(true);
    let mut held: BTreeMap<u16, Bytes> = BTreeMap::new();
    let mut next_seq: Option<u16> = None;
    while !stopped(stop) && !tx.closed() {
        let n = match socket.recv(&mut buf) {
            Ok(n) => n,
            Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => continue,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => {
                tracing::debug!("UDP in: {e}");
                break;
            }
        };
        let d = &buf[..n];
        if d.is_empty() {
            continue;
        }
        let is_rtp = *rtp.get_or_insert_with(|| d[0] != 0x47 && d[0] >> 6 == 2);
        if !is_rtp {
            if !tx.send(Bytes::copy_from_slice(d)) {
                break;
            }
            continue;
        }
        let Some((seq, payload)) = rtp_payload(d) else { continue };
        if next_seq.is_some_and(|e| seq.wrapping_sub(e) > 0x8000) {
            continue; // late or repeated
        }
        held.insert(seq, Bytes::copy_from_slice(payload));
        let mut expect = *next_seq.get_or_insert(seq);
        // what's in order goes on; a gap is waited for until the window is full
        loop {
            if let Some(p) = held.remove(&expect) {
                if !tx.send(p) {
                    return;
                }
                expect = expect.wrapping_add(1);
                continue;
            }
            if held.len() >= REORDER {
                // lost: carry on from the oldest held (in sequence order from `expect`)
                let first = *held.keys().min_by_key(|k| k.wrapping_sub(expect)).expect("not empty");
                expect = first;
                continue;
            }
            break;
        }
        next_seq = Some(expect);
    }
}

/// An RTP packet's sequence number and payload (RFC 3550 §5.1: CSRCs, the header extension and
/// padding skipped). `None` when it isn't one.
pub(crate) fn rtp_payload(d: &[u8]) -> Option<(u16, &[u8])> {
    if d.len() < 12 || d[0] >> 6 != 2 {
        return None;
    }
    let cc = (d[0] & 0x0f) as usize;
    let mut at = 12 + 4 * cc;
    if d[0] & 0x10 != 0 {
        let ext = d.get(at + 2..at + 4)?;
        at += 4 + 4 * u16::from_be_bytes([ext[0], ext[1]]) as usize;
    }
    let mut end = d.len();
    if d[0] & 0x20 != 0 {
        end = end.checked_sub(*d.last()? as usize)?;
    }
    if at > end {
        return None;
    }
    Some((u16::from_be_bytes([d[2], d[3]]), &d[at..end]))
}
