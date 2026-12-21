//! Just enough STUN (RFC 8489) to ask servers which address and port they see this computer
//! at: a Binding request, and the (XOR-)MAPPED-ADDRESS in the answer.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, ToSocketAddrs, UdpSocket};
use std::time::{Duration, Instant};

const MAGIC: u32 = 0x2112_A442;
const BINDING_REQUEST: u16 = 0x0001;
const BINDING_SUCCESS: u16 = 0x0101;
const MAPPED_ADDRESS: u16 = 0x0001;
const XOR_MAPPED_ADDRESS: u16 = 0x0020;

/// A STUN server's address from an ICE server URL (`stun:host:port`, `stun:host`), resolved to
/// the family asked for.
pub(crate) fn resolve(url: &str, v6: bool) -> Option<SocketAddr> {
    let rest = url.strip_prefix("stun:")?;
    let rest = rest.split('?').next()?;
    let with_port = if rest.starts_with('[') {
        if rest.contains("]:") { rest.to_string() } else { format!("{rest}:3478") }
    } else if rest.contains(':') {
        rest.to_string()
    } else {
        format!("{rest}:3478")
    };
    with_port.to_socket_addrs().ok()?.find(|a| a.is_ipv6() == v6)
}

fn request(id: &[u8; 12]) -> [u8; 20] {
    let mut b = [0u8; 20];
    b[0..2].copy_from_slice(&BINDING_REQUEST.to_be_bytes());
    // no attributes: length 0
    b[4..8].copy_from_slice(&MAGIC.to_be_bytes());
    b[8..20].copy_from_slice(id);
    b
}

/// The address a Binding success answer reports, if `packet` is one for transaction `id`.
fn mapped(packet: &[u8], id: &[u8; 12]) -> Option<SocketAddr> {
    if packet.len() < 20
        || u16::from_be_bytes([packet[0], packet[1]]) != BINDING_SUCCESS
        || u32::from_be_bytes([packet[4], packet[5], packet[6], packet[7]]) != MAGIC
        || &packet[8..20] != id
    {
        return None;
    }
    let length = u16::from_be_bytes([packet[2], packet[3]]) as usize;
    let body = packet.get(20..20 + length)?;
    let mut plain = None;
    let mut at = 0;
    while at + 4 <= body.len() {
        let kind = u16::from_be_bytes([body[at], body[at + 1]]);
        let len = u16::from_be_bytes([body[at + 2], body[at + 3]]) as usize;
        let value = body.get(at + 4..at + 4 + len)?;
        match kind {
            XOR_MAPPED_ADDRESS => return address(value, Some(&packet[4..20])),
            MAPPED_ADDRESS => plain = address(value, None),
            _ => {}
        }
        at += 4 + len.div_ceil(4) * 4;
    }
    plain
}

/// A (XOR-)MAPPED-ADDRESS value; `xor` is the magic cookie and transaction id to undo it with.
fn address(v: &[u8], xor: Option<&[u8]>) -> Option<SocketAddr> {
    if v.len() < 4 {
        return None;
    }
    let mask = |i: usize| xor.map_or(0, |x| x[i]);
    let port = u16::from_be_bytes([v[2] ^ mask(0), v[3] ^ mask(1)]);
    match v[1] {
        1 if v.len() >= 8 => {
            let ip: [u8; 4] = std::array::from_fn(|i| v[4 + i] ^ mask(i));
            Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::from(ip)), port))
        }
        2 if v.len() >= 20 => {
            let ip: [u8; 16] = std::array::from_fn(|i| v[4 + i] ^ mask(i));
            Some(SocketAddr::new(IpAddr::V6(Ipv6Addr::from(ip)), port))
        }
        _ => None,
    }
}

/// Asks each of `servers` from the one `socket` which address they see it at, waiting at most
/// `within` (requests sent again after 0.5 s and 1.5 s, as UDP can lose them). One answer per
/// server, `None` where none came.
pub(crate) fn ask(socket: &UdpSocket, servers: &[SocketAddr], within: Duration) -> Vec<Option<SocketAddr>> {
    let ids: Vec<[u8; 12]> = servers.iter().map(|_| crate::secret()).collect();
    let mut answers: Vec<Option<SocketAddr>> = vec![None; servers.len()];
    let start = Instant::now();
    let resend = [Duration::ZERO, Duration::from_millis(500), Duration::from_millis(1500)];
    let mut sent = 0;
    let mut buf = [0u8; 1500];
    while answers.iter().any(Option::is_none) && start.elapsed() < within {
        if sent < resend.len() && start.elapsed() >= resend[sent] {
            for (i, server) in servers.iter().enumerate() {
                if answers[i].is_none() {
                    let _ = socket.send_to(&request(&ids[i]), server);
                }
            }
            sent += 1;
        }
        let next = resend.get(sent).copied().unwrap_or(within).min(within);
        let wait = next.saturating_sub(start.elapsed()).max(Duration::from_millis(10));
        let _ = socket.set_read_timeout(Some(wait));
        if let Ok((n, from)) = socket.recv_from(&mut buf)
            && let Some(i) = servers.iter().position(|s| *s == from)
            && let Some(a) = mapped(&buf[..n], &ids[i])
        {
            answers[i] = Some(a);
        }
    }
    answers
}

#[cfg(test)]
#[path = "tests/stun.rs"]
mod tests;
