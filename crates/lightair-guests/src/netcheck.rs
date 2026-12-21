//! The host's network check: will guests reach this computer directly?
//!
//! One UDP socket asks two STUN servers (at different addresses) which public address and port
//! they see it at. The same port from both means the network's address translation keeps one
//! public port per local one whatever it talks to (lenient, endpoint-independent mapping): both
//! ends learn their public address from STUN and a direct path opens (hole punching). A
//! different port (or address) for each server means strict (symmetric) translation, which gives
//! each destination its own port: a guest can't use the one STUN reported, so direct calls fail
//! with many guests and a relay is needed. A private address behind a shared public one is
//! carrier-grade NAT, lenient in most networks and fine. The check runs once, then again
//! whenever the network changes (`netwatch`).

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::time::{Duration, SystemTime};

/// How the network translates addresses, as far as direct calls care.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Nat {
    /// Not checked yet, or being checked for the first time.
    #[default]
    Checking,
    /// No translation: this computer's own address is public.
    Open,
    /// Lenient translation (one public port per local one): direct calls work with most guests.
    Lenient,
    /// Lenient, behind a carrier's shared public address (carrier-grade NAT): direct calls
    /// still work with most guests.
    Carrier,
    /// Strict (symmetric) translation: each destination gets its own public port, so direct
    /// calls are unreliable and a relay is needed.
    Strict,
    /// No STUN server answered: UDP is blocked, or there's no internet.
    Blocked,
    /// Only one server answered, so the kind couldn't be told.
    Unknown,
}

impl Nat {
    /// Whether direct calls work with most guests from this network.
    pub fn direct_calls_work(self) -> bool {
        matches!(self, Nat::Open | Nat::Lenient | Nat::Carrier | Nat::Unknown)
    }

    /// The verdict in words, for the host ("Direct calls work with most guests", or why not).
    pub fn describe(self) -> &'static str {
        match self {
            Nat::Checking => "Checking your network…",
            Nat::Open | Nat::Lenient | Nat::Carrier | Nat::Unknown => "Direct calls work with most guests",
            Nat::Strict => "Your network makes direct calls unreliable: add a relay",
            Nat::Blocked => "Your network blocks direct calls: add a relay",
        }
    }
}

/// What the network check found, for the invite sheet and Settings › Guests.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct NetworkCheck {
    pub nat: Nat,
    /// This computer's IPv4 address on its network.
    pub local: Option<Ipv4Addr>,
    /// The public IPv4 address and port the first STUN server saw.
    pub public: Option<SocketAddr>,
    /// Reachable over IPv6 with no translation in the way (a guest with IPv6 connects directly
    /// whatever the IPv4 verdict).
    pub ipv6: Option<Ipv6Addr>,
    /// When it was last checked.
    pub checked: Option<SystemTime>,
    /// A check is running (a first one, or after the network changed).
    pub checking: bool,
    /// The router, if it answers NAT-PMP or PCP (so it can open a port for each call).
    pub router: Option<crate::Router>,
}

impl NetworkCheck {
    /// Whether direct calls work with most guests.
    pub fn direct_calls_work(&self) -> bool {
        self.nat.direct_calls_work() || self.ipv6.is_some()
    }

    /// The verdict in words, IPv6 counted: a strict IPv4 network with IPv6 still reaches guests
    /// who have IPv6.
    pub fn describe(&self) -> &'static str {
        match (self.nat, self.ipv6.is_some()) {
            (Nat::Strict | Nat::Blocked, true) => {
                "Direct calls work with guests who have IPv6; for the rest, add a relay"
            }
            (nat, _) => nat.describe(),
        }
    }
}

/// The STUN servers' addresses for the check: the first two IPv4 ones at different addresses
/// among the ICE servers.
fn servers(ice: &[String]) -> Vec<SocketAddr> {
    let mut out: Vec<SocketAddr> = Vec::new();
    for url in ice {
        if let Some(a) = crate::stun::resolve(url, false)
            && !out.iter().any(|o| o.ip() == a.ip())
        {
            out.push(a);
        }
        if out.len() == 2 {
            break;
        }
    }
    out
}

/// Runs the check (a few seconds at most). `router_external`: the public address the router
/// reports through NAT-PMP or PCP, if it answers (a private or shared one means another NAT
/// beyond it: carrier-grade).
pub(crate) fn run(ice: &[String], router_external: Option<Ipv4Addr>) -> NetworkCheck {
    let local = crate::net::ipv4_address();
    let servers = servers(ice);
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok();
    let answers = match (&socket, servers.is_empty()) {
        (Some(s), false) => crate::stun::ask(s, &servers, Duration::from_millis(2500)),
        _ => Vec::new(),
    };
    let seen: Vec<SocketAddr> = answers.iter().flatten().copied().collect();
    let public = seen.first().copied();
    let nat = match (seen.as_slice(), local) {
        ([], _) => Nat::Blocked,
        ([a], _) if servers.len() >= 2 => match (a.ip(), local) {
            (IpAddr::V4(p), Some(l)) if p == l => Nat::Open,
            _ => Nat::Unknown,
        },
        ([a, b, ..], _) if a != b => Nat::Strict,
        ([a, ..], Some(l)) if a.ip() == IpAddr::V4(l) => Nat::Open,
        ([a, ..], l) => {
            let IpAddr::V4(public_ip) = a.ip() else { return NetworkCheck::default() };
            let shared = l.is_some_and(crate::net::is_carrier_v4)
                || router_external.is_some_and(|r| !crate::net::is_public_v4(r) || r != public_ip);
            if shared { Nat::Carrier } else { Nat::Lenient }
        }
    };
    // IPv6: a STUN server that sees this computer's own IPv6 address means no translation
    let ipv6 = crate::net::ipv6_address().and_then(|own| {
        let server = ice.iter().find_map(|u| crate::stun::resolve(u, true))?;
        let s = UdpSocket::bind((Ipv6Addr::UNSPECIFIED, 0)).ok()?;
        let seen = crate::stun::ask(&s, &[server], Duration::from_millis(1500)).into_iter().next().flatten()?;
        (seen.ip() == IpAddr::V6(own)).then_some(own)
    });
    NetworkCheck { nat, local, public, ipv6, checked: Some(SystemTime::now()), checking: false, router: None }
}
