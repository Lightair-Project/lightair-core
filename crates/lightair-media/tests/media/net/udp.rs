//! MPEG-TS in UDP datagrams: bare, in RTP (named by the scheme or found by itself), put back in
//! order, and in a multicast group.

use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::time::Duration;

use lightair_media::packet::TrackKind;
use socket2::{Domain, Protocol, Socket, Type};

use super::kit::*;

/// A socket that sends to `port` on this computer, and learns when nothing listens there.
pub fn sender_to(port: u16) -> UdpSocket {
    let s = UdpSocket::bind("127.0.0.1:0").expect("a socket");
    s.connect(("127.0.0.1", port)).expect("an address");
    s.set_nonblocking(true).expect("non-blocking");
    s
}

/// Sends empty datagrams (the input skips them: they are no part of any stream) until something
/// is bound to the port: a datagram to a port nobody holds comes back as "connection refused" on
/// the next call.
pub fn wait_until_bound(s: &UdpSocket) {
    let mut buf = [0u8; 16];
    for _ in 0..5000 {
        s.send(&[]).expect("a probe goes");
        std::thread::sleep(Duration::from_millis(1));
        match s.recv(&mut buf) {
            Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused => continue,
            _ => return,
        }
    }
    panic!("the input never bound its port");
}

/// An RTP packet carrying transport stream packets (RFC 2250: payload type 33, 90 kHz).
fn rtp(seq: u16, payload: &[u8]) -> Vec<u8> {
    let mut p = vec![0x80, 33, (seq >> 8) as u8, seq as u8];
    p.extend_from_slice(&(seq as u32 * 3000).to_be_bytes());
    p.extend_from_slice(&0x1234_5678u32.to_be_bytes());
    p.extend_from_slice(payload);
    p
}

#[test]
fn a_transport_stream_in_datagrams_gives_the_packets_it_gives_from_a_file() {
    let g = Guard::new();
    let port = free_udp_port();
    // two pictures more than we compare: the demuxer holds back the last one or two until the stream ends
    let clip = ts_clip(0, PICTURES + 2, 10);
    let opened = open_live(&format!("udp://127.0.0.1:{port}"), &g.stop());
    let tx = sender_to(port);
    wait_until_bound(&tx);
    for chunk in clip.chunks(7 * 188) {
        tx.send(chunk).expect("sent");
    }
    let mut d = opened.join().expect("thread").expect("the input opens");
    assert_clip(&mut *d, &clip);
}

/// The clip as RTP packets (seven transport packets each) numbered from `seq`.
fn rtp_clip(clip: &[u8], seq: u16) -> Vec<Vec<u8>> {
    clip.chunks(7 * 188).enumerate().map(|(i, c)| rtp(seq.wrapping_add(i as u16), c)).collect()
}

#[test]
fn rtp_is_found_inside_a_plain_udp_address() {
    let g = Guard::new();
    let port = free_udp_port();
    let clip = ts_clip(0, PICTURES + 2, 10);
    let opened = open_live(&format!("udp://127.0.0.1:{port}"), &g.stop());
    let tx = sender_to(port);
    wait_until_bound(&tx);
    for p in rtp_clip(&clip, 1) {
        tx.send(&p).expect("sent");
    }
    let mut d = opened.join().expect("thread").expect("the input opens");
    assert_clip(&mut *d, &clip);
}

#[test]
fn rtp_packets_that_arrive_out_of_order_or_twice_are_put_right() {
    let g = Guard::new();
    let port = free_udp_port();
    let clip = ts_clip(0, PICTURES + 2, 10);
    let opened = open_live(&format!("rtp://127.0.0.1:{port}"), &g.stop());
    let tx = sender_to(port);
    wait_until_bound(&tx);
    let mut packets = rtp_clip(&clip, 1);
    assert!(packets.len() > 8, "a clip of {} packets is too short to shuffle", packets.len());
    // neighbours swapped after the first (which says where the sequence starts), one packet
    // sent twice
    for pair in packets[1..].chunks_mut(2) {
        pair.reverse();
    }
    packets.insert(5, packets[4].clone());
    for p in &packets {
        tx.send(p).expect("sent");
    }
    let mut d = opened.join().expect("thread").expect("the input opens");
    assert_clip(&mut *d, &clip);
}

/// Whether this computer sends a datagram to a multicast group on the loopback and gets it
/// back on a socket that joined (it often can't: no multicast route, a sandbox).
fn multicast_works(group: Ipv4Addr, port: u16) -> bool {
    let attempt = || -> std::io::Result<bool> {
        let rx = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
        rx.set_reuse_address(true)?;
        #[cfg(unix)]
        rx.set_reuse_port(true)?;
        rx.bind(&SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, port).into())?;
        rx.join_multicast_v4(&group, &Ipv4Addr::LOCALHOST)?;
        let rx: UdpSocket = rx.into();
        rx.set_read_timeout(Some(Duration::from_millis(500)))?;
        let tx = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
        tx.set_multicast_if_v4(&Ipv4Addr::LOCALHOST)?;
        tx.set_multicast_loop_v4(true)?;
        tx.send_to(b"ping", &SocketAddrV4::new(group, port).into())?;
        let mut buf = [0u8; 8];
        Ok(rx.recv(&mut buf).is_ok_and(|n| &buf[..n] == b"ping"))
    };
    attempt().unwrap_or(false)
}

#[test]
fn a_multicast_group_is_joined() {
    let group = Ipv4Addr::new(239, 7, 7, 7);
    let port = free_udp_port();
    if !multicast_works(group, port) {
        eprintln!("skipped: this computer doesn't carry multicast on the loopback");
        return;
    }
    let g = Guard::new();
    let opened = open_live(&format!("udp://@{group}:{port}?localaddr=127.0.0.1"), &g.stop());
    let tx = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP)).expect("a socket");
    tx.set_multicast_if_v4(&Ipv4Addr::LOCALHOST).expect("the loopback");
    tx.set_multicast_loop_v4(true).expect("loop");
    let to = SocketAddrV4::new(group, port).into();
    // nobody says when the input has joined: the stream is sent over and over, one key frame
    // interval at a time with its tables, until the input has opened; then it is read as it comes
    let sender = {
        let stop = g.stop();
        std::thread::spawn(move || {
            let mut mux = crate::support::ts::Mux::new();
            let mut next = 0usize;
            while !stop.load(std::sync::atomic::Ordering::SeqCst) {
                let before = mux.out.len();
                mux.psi(&[
                    crate::support::ts::h264(crate::support::ts::VIDEO_PID),
                    crate::support::ts::aac(crate::support::ts::AUDIO_PID),
                ]);
                add_pictures(&mut mux, next, 5, 5);
                next += 5;
                for chunk in mux.out[before..].chunks(7 * 188) {
                    let _ = tx.send_to(chunk, &to);
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        })
    };
    let mut d = opened.join().expect("thread").expect("the input opens");
    let got = read_until(&mut *d, |p| p.len() >= 20);
    g.end();
    sender.join().expect("the sender ends");
    let video = of_kind(&*d, &got, TrackKind::Video);
    assert!(video[0].keyframe, "a picture stream starts at a key frame");
    for w in video.windows(2) {
        assert_eq!(w[1].pts - w[0].pts, VIDEO_TICKS as i64, "pictures a frame apart");
    }
}
