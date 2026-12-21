//! What's said to the router and read from it, against the layouts in RFC 6887 (PCP) and
//! RFC 6886 (NAT-PMP).

use super::*;

const NONCE: [u8; 12] = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12];

/// A PCP MAP response (RFC 6887 §7.2 and §11.1) for `nonce`: result `code`, the mapped port and
/// address.
fn pcp_map_response(nonce: &[u8; 12], code: u8, lifetime: u32, port: u16, external: [u8; 4]) -> Vec<u8> {
    let mut p = vec![2, 0x81, 0, code];
    p.extend_from_slice(&lifetime.to_be_bytes());
    p.extend_from_slice(&[0, 0, 0, 7]); // epoch time
    p.extend_from_slice(&[0; 12]); // reserved
    p.extend_from_slice(nonce);
    p.extend_from_slice(&[17, 0, 0, 0]); // UDP, reserved
    p.extend_from_slice(&50_000u16.to_be_bytes()); // internal port
    p.extend_from_slice(&port.to_be_bytes()); // assigned external port
    p.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xff]);
    p.extend_from_slice(&external);
    p
}

#[test]
fn a_pcp_map_request_is_laid_out_as_rfc_6887_says() {
    let req = pcp_request(1, 3600, Ipv4Addr::new(192, 168, 1, 20), Some((&NONCE, 50_000, 50_000)));
    let mut want = vec![2, 1, 0, 0, 0, 0, 0x0e, 0x10];
    want.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xff, 192, 168, 1, 20]);
    want.extend_from_slice(&NONCE);
    want.extend_from_slice(&[17, 0, 0, 0]);
    want.extend_from_slice(&[0xc3, 0x50, 0xc3, 0x50]);
    want.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xff, 0, 0, 0, 0]);
    assert_eq!(req, want);
}

#[test]
fn a_pcp_map_answer_gives_the_public_address_and_port() {
    let p = pcp_map_response(&NONCE, 0, 1800, 61_000, [203, 0, 113, 9]);
    match pcp_answer(&p, 1, Some(&NONCE)) {
        Some(Answer::Ok { external, port, lifetime }) => {
            assert_eq!((external, port, lifetime), (Some(Ipv4Addr::new(203, 0, 113, 9)), 61_000, 1800));
        }
        _ => panic!("a good answer wasn't read"),
    }
}

#[test]
fn a_pcp_answer_for_another_request_is_ignored() {
    let mut other = NONCE;
    other[0] = 99;
    let p = pcp_map_response(&other, 0, 1800, 61_000, [203, 0, 113, 9]);
    assert!(pcp_answer(&p, 1, Some(&NONCE)).is_none());
}

#[test]
fn a_pcp_refusal_says_its_result_code() {
    // 8: NO_RESOURCES
    let p = pcp_map_response(&NONCE, 8, 0, 0, [0, 0, 0, 0]);
    assert!(matches!(pcp_answer(&p, 1, Some(&NONCE)), Some(Answer::Refused(8))));
}

#[test]
fn a_router_answering_pcp_as_nat_pmp_is_taken_for_a_nat_pmp_one() {
    // RFC 6887 §9: a NAT-PMP server answers a version it doesn't know with its own version (0)
    // and "unsupported version"
    let p = [0, 0x81, 0, 1, 0, 0, 0, 0];
    assert!(matches!(pcp_answer(&p, 1, Some(&NONCE)), Some(Answer::NatPmpOnly)));
}

#[test]
fn a_nat_pmp_address_answer_gives_the_public_address() {
    // RFC 6886 §3.2: version, 128 + 0, result, seconds since start, the address
    let p = [0, 128, 0, 0, 0, 0, 0x01, 0x00, 198, 51, 100, 7];
    match natpmp_answer(&p, 0) {
        Some(Answer::Ok { external, .. }) => assert_eq!(external, Some(Ipv4Addr::new(198, 51, 100, 7))),
        _ => panic!("a good answer wasn't read"),
    }
}

#[test]
fn a_nat_pmp_map_answer_gives_the_port_and_lifetime() {
    // RFC 6886 §3.3: version, 128 + 1, result, seconds since start, internal port, mapped
    // external port, lifetime
    let p = [0, 129, 0, 0, 0, 0, 0x01, 0x00, 0xc3, 0x50, 0xee, 0x48, 0, 0, 0x0e, 0x10];
    match natpmp_answer(&p, 1) {
        Some(Answer::Ok { port, lifetime, .. }) => assert_eq!((port, lifetime), (61_000, 3600)),
        _ => panic!("a good answer wasn't read"),
    }
}

#[test]
fn a_nat_pmp_refusal_says_its_result_code() {
    // 2: not authorized / refused
    let p = [0, 129, 0, 2, 0, 0, 0x01, 0x00, 0xc3, 0x50, 0, 0, 0, 0, 0, 0];
    assert!(matches!(natpmp_answer(&p, 1), Some(Answer::Refused(2))));
}
