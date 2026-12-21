//! This computer's addresses and the UDP ports a guest's connection uses.
//!
//! A connection binds every interface of both families: IPv4 (`0.0.0.0`) and, when this computer
//! has a route out over IPv6, IPv6 (`[::]`), so a guest on a network with IPv6 (many mobile and
//! fibre networks) reaches it without address translation in the way. webrtc-rs expands each
//! wildcard into one socket per interface address (loopback and link-local left out) and gathers
//! a host candidate for each, and a STUN (server-reflexive) one through each STUN server that has
//! an address of that family.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, UdpSocket};

/// The ports a connection's random port is chosen from (the dynamic range).
const RANDOM_PORTS: std::ops::RangeInclusive<u16> = 49152..=65535;

/// This computer's IPv4 address on its network (the one its traffic leaves from).
pub(crate) fn ipv4_address() -> Option<Ipv4Addr> {
    // no packet is sent: connecting a UDP socket only picks the route
    let s = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    s.connect((Ipv4Addr::new(192, 0, 2, 1), 9)).ok()?;
    match s.local_addr().ok()?.ip() {
        IpAddr::V4(a) if !a.is_unspecified() && !a.is_loopback() => Some(a),
        _ => None,
    }
}

/// This computer's IPv6 address for reaching the internet, if it has a route out over IPv6.
pub(crate) fn ipv6_address() -> Option<Ipv6Addr> {
    let s = UdpSocket::bind((Ipv6Addr::UNSPECIFIED, 0)).ok()?;
    // a global address (documentation prefixes have no route, so a real one): only the route
    s.connect((Ipv6Addr::new(0x2606, 0x4700, 0x4700, 0, 0, 0, 0, 0x1111), 9)).ok()?;
    match s.local_addr().ok()?.ip() {
        IpAddr::V6(a) if usable_v6(a) => Some(a),
        _ => None,
    }
}

/// An IPv6 address that can reach beyond this link.
pub(crate) fn usable_v6(a: Ipv6Addr) -> bool {
    let s = a.segments();
    !a.is_unspecified() && !a.is_loopback() && !a.is_multicast() && (s[0] & 0xffc0) != 0xfe80
}

/// A private IPv4 address (RFC 1918), not reachable from the internet.
pub(crate) fn is_private_v4(a: Ipv4Addr) -> bool {
    a.is_private() || a.is_link_local()
}

/// An address in the shared range carrier-grade NATs use (100.64.0.0/10, RFC 6598).
pub(crate) fn is_carrier_v4(a: Ipv4Addr) -> bool {
    let o = a.octets();
    o[0] == 100 && (o[1] & 0xc0) == 64
}

/// A public IPv4 address: none of the private, shared, loopback or special ranges.
pub(crate) fn is_public_v4(a: Ipv4Addr) -> bool {
    !(is_private_v4(a)
        || is_carrier_v4(a)
        || a.is_loopback()
        || a.is_unspecified()
        || a.is_broadcast()
        || a.is_multicast()
        || a.is_documentation()
        || a.octets()[0] == 0)
}

/// Whether `port` can be bound for UDP on every IPv4 interface and, if `v6`, every IPv6 one.
fn free(port: u16, v6: bool) -> bool {
    UdpSocket::bind((Ipv4Addr::UNSPECIFIED, port)).is_ok()
        && (!v6 || UdpSocket::bind((Ipv6Addr::UNSPECIFIED, port)).is_ok())
}

/// The UDP port a connection uses: `wanted` (a same-network guest's forwarded slot) when it's
/// free, else a random one from the dynamic range (so nothing about the connection is
/// predictable from outside). 0 asks for a random one.
pub(crate) fn pick_port(wanted: u16, v6: bool) -> u16 {
    if wanted != 0 && free(wanted, v6) {
        return wanted;
    }
    let span = (RANDOM_PORTS.end() - RANDOM_PORTS.start()) as u32 + 1;
    for _ in 0..32 {
        let mut b = [0u8; 4];
        let _ = getrandom::fill(&mut b);
        let port = RANDOM_PORTS.start() + (u32::from_le_bytes(b) % span) as u16;
        if free(port, v6) {
            return port;
        }
    }
    // the system's own choice, per socket, if no random port was free
    0
}

/// The addresses a connection binds: every IPv4 interface, and every IPv6 one when there's a way
/// out over IPv6.
pub(crate) fn bind_addresses(port: u16, v6: bool) -> Vec<String> {
    let mut out = vec![format!("0.0.0.0:{port}")];
    if v6 {
        out.push(format!("[::]:{port}"));
    }
    out
}
