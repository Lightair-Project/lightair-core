//! Asking the router to open a port: PCP (RFC 6887) and its predecessor NAT-PMP (RFC 6886),
//! both small UDP exchanges with the default gateway on port 5351. Written here from the RFCs.
//!
//! A guest's connection asks for its UDP port to be mapped while it lasts, so the host stays
//! reachable even when the guest's own network is strict; the mapped address goes to the guest
//! as one more candidate. Mappings are asked for a while ([`LIFETIME`]) and renewed at half of
//! it, and taken down (a request with lifetime 0) when the connection ends, when the last invite
//! goes and when the network changes. PCP is tried first; a router that answers it in NAT-PMP's
//! shape (or only answers NAT-PMP) gets NAT-PMP.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, UdpSocket};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex};

const PORT: u16 = 5351;
/// How long a mapping is asked for, in seconds (renewed at half).
const LIFETIME: u32 = 3600;
/// Each request is sent again after these, then given up (a router on this network answers in
/// milliseconds).
const RESEND: [Duration; 3] = [Duration::from_millis(250), Duration::from_millis(500), Duration::from_millis(750)];

const PCP_VERSION: u8 = 2;
const PCP_ANNOUNCE: u8 = 0;
const PCP_MAP: u8 = 1;
const UDP: u8 = 17;
const NATPMP_ADDRESS: u8 = 0;
const NATPMP_MAP_UDP: u8 = 1;

/// Which protocol the router speaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Protocol {
    Pcp,
    NatPmp,
}

impl Protocol {
    pub fn label(self) -> &'static str {
        match self {
            Protocol::Pcp => "PCP",
            Protocol::NatPmp => "NAT-PMP",
        }
    }
}

/// What the router said when asked: the protocol it answers, and its public address if it told.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Router {
    pub protocol: Protocol,
    pub gateway: Ipv4Addr,
    pub external: Option<Ipv4Addr>,
}

/// One open port on the router.
#[derive(Debug, Clone)]
struct Mapping {
    protocol: Protocol,
    gateway: Ipv4Addr,
    local: Ipv4Addr,
    nonce: [u8; 12],
    internal: u16,
    external: SocketAddrV4,
    renew_at: Instant,
}

/// The router: the default gateway (a development build takes `LIGHTAIR_GUESTS_GATEWAY` instead,
/// to try the protocols against a stand-in).
fn gateway() -> Option<Ipv4Addr> {
    #[cfg(debug_assertions)]
    if let Some(g) = std::env::var("LIGHTAIR_GUESTS_GATEWAY").ok().and_then(|g| g.parse().ok()) {
        return Some(g);
    }
    crate::netwatch::gateway_v4()
}

fn socket(local: Ipv4Addr) -> Option<UdpSocket> {
    UdpSocket::bind((local, 0)).ok()
}

/// Sends `request` to the gateway and returns the first answer `accept` takes, trying again a
/// few times.
fn exchange(
    s: &UdpSocket,
    gateway: Ipv4Addr,
    request: &[u8],
    accept: &mut dyn FnMut(&[u8]) -> Option<Answer>,
) -> Option<Answer> {
    let to = SocketAddr::new(IpAddr::V4(gateway), PORT);
    let mut buf = [0u8; 1100];
    for wait in RESEND {
        s.send_to(request, to).ok()?;
        let until = Instant::now() + wait;
        while Instant::now() < until {
            let _ = s.set_read_timeout(Some(until.saturating_duration_since(Instant::now()).max(Duration::from_millis(5))));
            match s.recv_from(&mut buf) {
                Ok((n, from)) if from.ip() == IpAddr::V4(gateway) => {
                    if let Some(a) = accept(&buf[..n]) {
                        return Some(a);
                    }
                }
                Ok(_) => {}
                Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => break,
                // the gateway's port is closed (ICMP): nothing listens there
                Err(_) => return None,
            }
        }
    }
    None
}

/// What came back.
enum Answer {
    /// PCP or NAT-PMP success: the external address (if the answer carries one) and port.
    Ok { external: Option<Ipv4Addr>, port: u16, lifetime: u32 },
    /// The router speaks NAT-PMP only (it answered PCP in NAT-PMP's shape).
    NatPmpOnly,
    /// The router refused, with its result code.
    Refused(u16),
}

fn v4_mapped(a: Ipv4Addr) -> [u8; 16] {
    Ipv4Addr::to_ipv6_mapped(&a).octets()
}

fn from_mapped(b: &[u8]) -> Option<Ipv4Addr> {
    Ipv6Addr::from(<[u8; 16]>::try_from(b).ok()?).to_ipv4_mapped()
}

/// A PCP request: the common header, then a MAP opcode's fields if `map` is given.
fn pcp_request(opcode: u8, lifetime: u32, local: Ipv4Addr, map: Option<(&[u8; 12], u16, u16)>) -> Vec<u8> {
    let mut b = Vec::with_capacity(60);
    b.extend_from_slice(&[PCP_VERSION, opcode, 0, 0]);
    b.extend_from_slice(&lifetime.to_be_bytes());
    b.extend_from_slice(&v4_mapped(local));
    if let Some((nonce, internal, suggested)) = map {
        b.extend_from_slice(nonce);
        b.extend_from_slice(&[UDP, 0, 0, 0]);
        b.extend_from_slice(&internal.to_be_bytes());
        b.extend_from_slice(&suggested.to_be_bytes());
        // any external IPv4 address
        b.extend_from_slice(&v4_mapped(Ipv4Addr::UNSPECIFIED));
    }
    b
}

/// A PCP answer to `opcode` (and for a MAP, to `nonce`).
fn pcp_answer(p: &[u8], opcode: u8, nonce: Option<&[u8; 12]>) -> Option<Answer> {
    if p.len() >= 4 && p[0] == 0 {
        // NAT-PMP's "unsupported version": this router speaks NAT-PMP only
        return Some(Answer::NatPmpOnly);
    }
    if p.len() < 24 || p[0] != PCP_VERSION || p[1] != (0x80 | opcode) {
        return None;
    }
    let result = p[3] as u16;
    let lifetime = u32::from_be_bytes([p[4], p[5], p[6], p[7]]);
    if result != 0 {
        return Some(Answer::Refused(result));
    }
    match nonce {
        None => Some(Answer::Ok { external: None, port: 0, lifetime }),
        Some(n) => {
            if p.len() < 60 || &p[24..36] != n || p[36] != UDP {
                return None;
            }
            let port = u16::from_be_bytes([p[42], p[43]]);
            Some(Answer::Ok { external: from_mapped(&p[44..60]), port, lifetime })
        }
    }
}

fn natpmp_answer(p: &[u8], opcode: u8) -> Option<Answer> {
    if p.len() < 8 || p[0] != 0 || p[1] != (0x80 | opcode) {
        return None;
    }
    let result = u16::from_be_bytes([p[2], p[3]]);
    if result != 0 {
        return Some(Answer::Refused(result));
    }
    match opcode {
        NATPMP_ADDRESS if p.len() >= 12 => {
            Some(Answer::Ok { external: Some(Ipv4Addr::new(p[8], p[9], p[10], p[11])), port: 0, lifetime: 0 })
        }
        NATPMP_MAP_UDP if p.len() >= 16 => Some(Answer::Ok {
            external: None,
            port: u16::from_be_bytes([p[10], p[11]]),
            lifetime: u32::from_be_bytes([p[12], p[13], p[14], p[15]]),
        }),
        _ => None,
    }
}

/// Asks the router which protocol it speaks and, through NAT-PMP, its public address. `None`
/// when there's no gateway or it answers neither (most routers with UPnP only, or with both
/// turned off).
pub(crate) fn probe() -> Option<Router> {
    let gateway = gateway()?;
    let local = crate::net::ipv4_address()?;
    tracing::debug!(%gateway, %local, "guests: asking the router for NAT-PMP or PCP");
    let s = socket(local)?;
    let natpmp_address = |s: &UdpSocket| {
        match exchange(s, gateway, &[0, NATPMP_ADDRESS], &mut |p| natpmp_answer(p, NATPMP_ADDRESS)) {
            Some(Answer::Ok { external, .. }) => external,
            _ => None,
        }
    };
    let pcp = exchange(&s, gateway, &pcp_request(PCP_ANNOUNCE, 0, local, None), &mut |p| {
        pcp_answer(p, PCP_ANNOUNCE, None)
    });
    match pcp {
        Some(Answer::Ok { .. }) => {
            // PCP has no "what's your address" question; NAT-PMP's, if it also speaks it
            Some(Router { protocol: Protocol::Pcp, gateway, external: natpmp_address(&s) })
        }
        _ => natpmp_address(&s).map(|e| Router { protocol: Protocol::NatPmp, gateway, external: Some(e) }),
    }
}

/// Asks `router` to map UDP `internal` (on this computer) to the same port outside, or any it
/// gives. The public address and port, or `None` if it refused or didn't answer.
fn map(router: &Router, internal: u16, nonce: [u8; 12]) -> Option<Mapping> {
    let local = crate::net::ipv4_address()?;
    let s = socket(local)?;
    let made = |protocol, external: Ipv4Addr, port: u16, lifetime: u32| Mapping {
        protocol,
        gateway: router.gateway,
        local,
        nonce,
        internal,
        external: SocketAddrV4::new(external, port),
        renew_at: Instant::now() + Duration::from_secs((lifetime.max(120) / 2) as u64),
    };
    if router.protocol == Protocol::Pcp {
        let req = pcp_request(PCP_MAP, LIFETIME, local, Some((&nonce, internal, internal)));
        match exchange(&s, router.gateway, &req, &mut |p| pcp_answer(p, PCP_MAP, Some(&nonce))) {
            Some(Answer::Ok { external: Some(e), port, lifetime }) if port != 0 && !e.is_unspecified() => {
                return Some(made(Protocol::Pcp, e, port, lifetime));
            }
            Some(Answer::Refused(code)) => {
                tracing::info!(code, "guests: the router refused to open a port (PCP)");
                return None;
            }
            Some(Answer::NatPmpOnly) => {}
            _ => return None,
        }
    }
    let external = router.external?;
    let mut req = vec![0, NATPMP_MAP_UDP, 0, 0];
    req.extend_from_slice(&internal.to_be_bytes());
    req.extend_from_slice(&internal.to_be_bytes());
    req.extend_from_slice(&LIFETIME.to_be_bytes());
    match exchange(&s, router.gateway, &req, &mut |p| natpmp_answer(p, NATPMP_MAP_UDP)) {
        Some(Answer::Ok { port, lifetime, .. }) if port != 0 => Some(made(Protocol::NatPmp, external, port, lifetime)),
        Some(Answer::Refused(code)) => {
            tracing::info!(code, "guests: the router refused to open a port (NAT-PMP)");
            None
        }
        _ => None,
    }
}

/// Takes a mapping down (lifetime 0).
fn unmap(m: &Mapping) {
    let Some(s) = socket(m.local) else { return };
    match m.protocol {
        Protocol::Pcp => {
            let req = pcp_request(PCP_MAP, 0, m.local, Some((&m.nonce, m.internal, 0)));
            let _ = exchange(&s, m.gateway, &req, &mut |p| pcp_answer(p, PCP_MAP, Some(&m.nonce)));
        }
        Protocol::NatPmp => {
            let mut req = vec![0, NATPMP_MAP_UDP, 0, 0];
            req.extend_from_slice(&m.internal.to_be_bytes());
            req.extend_from_slice(&[0, 0, 0, 0, 0, 0]);
            let _ = exchange(&s, m.gateway, &req, &mut |p| natpmp_answer(p, NATPMP_MAP_UDP));
        }
    }
}

#[derive(Default)]
struct Held {
    /// By internal port; how many connections use each.
    mappings: HashMap<u16, (Mapping, usize)>,
    renewing: bool,
    stop: bool,
}

/// The ports this computer has open on the router, renewed while they're used.
#[derive(Default)]
pub(crate) struct Mapper {
    held: Mutex<Held>,
    wake: Condvar,
}

impl Mapper {
    /// Opens `internal` on `router` (or takes one more hold on it if it's open already): its
    /// public address. Blocks for up to about 1.5 s when the router doesn't answer.
    pub fn open(self: &Arc<Self>, router: &Router, internal: u16) -> Option<SocketAddrV4> {
        {
            let mut held = self.held.lock();
            if let Some((m, n)) = held.mappings.get_mut(&internal) {
                *n += 1;
                return Some(m.external);
            }
        }
        let m = map(router, internal, crate::secret())?;
        let external = m.external;
        tracing::info!(protocol = m.protocol.label(), internal, %external, "guests: the router opened a port");
        let mut held = self.held.lock();
        held.stop = false;
        held.mappings.insert(internal, (m, 1));
        if !held.renewing {
            held.renewing = true;
            let me = self.clone();
            let spawned = std::thread::Builder::new().name("lightair-guests-portmap".into()).spawn(move || me.renew());
            if spawned.is_err() {
                held.renewing = false;
            }
        }
        Some(external)
    }

    /// Lets go of one hold on `internal`; the last takes the mapping down.
    pub fn close(&self, internal: u16) {
        let gone = {
            let mut held = self.held.lock();
            match held.mappings.get_mut(&internal) {
                Some((_, n)) if *n > 1 => {
                    *n -= 1;
                    None
                }
                Some(_) => held.mappings.remove(&internal).map(|(m, _)| m),
                None => None,
            }
        };
        if let Some(m) = gone {
            std::thread::spawn(move || unmap(&m));
        }
    }

    /// Takes every mapping down (the last invite went, the network changed, Lightair quits).
    pub fn close_all(&self) {
        let gone: Vec<Mapping> = {
            let mut held = self.held.lock();
            held.stop = true;
            held.mappings.drain().map(|(_, (m, _))| m).collect()
        };
        self.wake.notify_all();
        if !gone.is_empty() {
            let _ = std::thread::Builder::new().name("lightair-guests-portmap".into()).spawn(move || {
                for m in &gone {
                    unmap(m);
                }
                tracing::info!(count = gone.len(), "guests: the router's ports were closed");
            });
        }
    }

    /// Renews mappings at half their lifetime until none is left.
    fn renew(self: Arc<Self>) {
        let mut held = self.held.lock();
        loop {
            if held.stop || held.mappings.is_empty() {
                held.renewing = false;
                return;
            }
            let now = Instant::now();
            let due: Vec<Mapping> =
                held.mappings.values().filter(|(m, _)| m.renew_at <= now).map(|(m, _)| m.clone()).collect();
            if due.is_empty() {
                let next = held.mappings.values().map(|(m, _)| m.renew_at).min().unwrap_or(now + Duration::from_secs(60));
                let _ = self.wake.wait_for(&mut held, next.saturating_duration_since(now));
                continue;
            }
            drop(held);
            let mut renewed = Vec::new();
            for m in due {
                let router = Router { protocol: m.protocol, gateway: m.gateway, external: Some(*m.external.ip()) };
                match map(&router, m.internal, m.nonce) {
                    Some(n) => renewed.push(n),
                    None => {
                        // try again in a minute
                        let mut m = m;
                        m.renew_at = Instant::now() + Duration::from_secs(60);
                        renewed.push(m);
                    }
                }
            }
            held = self.held.lock();
            for n in renewed {
                if let Some((m, _)) = held.mappings.get_mut(&n.internal) {
                    *m = n;
                }
            }
        }
    }
}

#[cfg(test)]
#[path = "tests/portmap.rs"]
mod tests;
