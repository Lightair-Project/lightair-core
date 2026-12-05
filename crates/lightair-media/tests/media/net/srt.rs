//! SRT: Lightair as the listener for a sender and as the caller for a listener (the peer is
//! `srt-tokio`, run here on the loopback), the payload room it announces, and encryption.

use std::net::SocketAddr;
use std::thread::JoinHandle;
use std::time::Instant;

use bytes::Bytes;
use futures::SinkExt;
use srt_tokio::SrtSocket;
use srt_tokio::options::PacketSize;

use super::kit::*;

/// What a message of seven transport packets is: the payload every sender sends.
const MESSAGE: usize = 7 * 188;
/// The headers an SRT packet adds in an IP datagram (IP 20, UDP 8, SRT 16): other senders take
/// the size a peer announces as the whole packet and keep the payload to what is left.
const HEADERS: u64 = 44;

fn local(port: u16) -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], port))
}

/// The SRT peer that sends `data` in messages of seven transport packets, as a caller to `port`
/// or as the listener on it, with a sender's own largest payload of 1456 (as other SRT senders
/// have), until told it was all read. Its thread's result is the largest payload the connection
/// came to.
pub struct Peer {
    done: tokio::sync::oneshot::Sender<()>,
    thread: JoinHandle<Result<u64, String>>,
}

impl Peer {
    pub fn send(data: Vec<u8>, port: u16, call: bool, passphrase: Option<&'static str>) -> Peer {
        let (done, wait) = tokio::sync::oneshot::channel::<()>();
        let thread = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("a runtime");
            rt.block_on(async move {
                let mut b = SrtSocket::builder().set(|o| o.sender.max_payload_size = PacketSize(1456));
                if let Some(p) = passphrase {
                    b = b.encryption(16, p);
                }
                let mut wait = wait;
                let connecting = async { if call { b.call(local(port), None).await } else { b.listen_on(port).await } };
                // a listener nobody gets through to is told to stop by `finish`
                let mut socket = tokio::select! {
                    s = connecting => s.map_err(|e| e.to_string())?,
                    _ = &mut wait => return Err("no connection came".to_string()),
                };
                let room = socket.settings().max_packet_size.0;
                for chunk in data.chunks(MESSAGE) {
                    socket.send((Instant::now(), Bytes::copy_from_slice(chunk))).await.map_err(|e| e.to_string())?;
                }
                // what was sent is delivered before the connection closes
                let _ = wait.await;
                let _ = socket.close_and_finish().await;
                Ok(room)
            })
        });
        Peer { done, thread }
    }

    pub fn finish(self) -> Result<u64, String> {
        let _ = self.done.send(());
        self.thread.join().expect("the peer's thread ends")
    }
}

fn clip() -> Vec<u8> {
    // two pictures more than are compared: the demuxer holds back the last ones until the stream ends
    ts_clip(0, PICTURES + 2, 10)
}

#[test]
fn a_sender_calling_lightairs_listener_gives_the_packets_a_file_gives() {
    let g = Guard::new();
    let port = free_udp_port();
    let clip = clip();
    let opened = open_live(&format!("srt://:{port}?mode=listener"), &g.stop());
    let peer = Peer::send(clip.clone(), port, true, None);
    let mut d = opened.join().expect("thread").expect("the input opens");
    assert_clip(&mut *d, &clip);
    peer.finish().expect("the sender's connection worked");
}

#[test]
fn lightair_calling_a_listener_gives_the_packets_a_file_gives() {
    let g = Guard::new();
    let port = free_udp_port();
    let clip = clip();
    let peer = Peer::send(clip.clone(), port, false, None);
    let opened = open_live(&format!("srt://127.0.0.1:{port}"), &g.stop());
    let mut d = opened.join().expect("thread").expect("the input opens");
    assert_clip(&mut *d, &clip);
    // the handshake Lightair sends as a caller says how large a payload it takes: room for
    // messages of seven transport packets in the eyes of senders that count the headers in it
    let room = peer.finish().expect("the listener's connection worked");
    assert!(
        room >= MESSAGE as u64 + HEADERS,
        "the largest payload the handshake came to is {room} bytes, too small for messages of {MESSAGE} bytes"
    );
}

#[test]
fn an_encrypted_stream_is_read_with_its_passphrase() {
    let g = Guard::new();
    let port = free_udp_port();
    let clip = clip();
    let opened =
        open_live(&format!("srt://:{port}?mode=listener&passphrase=correct-horse-battery&pbkeylen=16"), &g.stop());
    let peer = Peer::send(clip.clone(), port, true, Some("correct-horse-battery"));
    let mut d = opened.join().expect("thread").expect("the input opens");
    assert_clip(&mut *d, &clip);
    peer.finish().expect("the sender's connection worked");
}

#[test]
fn a_wrong_passphrase_is_refused_with_an_error_not_a_hang() {
    let g = Guard::new();
    let port = free_udp_port();
    let peer = Peer::send(ts_clip(0, 5, 5), port, false, Some("the-right-passphrase"));
    let opened = open_live(&format!("srt://127.0.0.1:{port}?passphrase=the-wrong-passphrase"), &g.stop());
    let started = Instant::now();
    let err = match opened.join().expect("thread") {
        Ok(_) => panic!("a stream with the wrong passphrase opened"),
        Err(e) => e.to_string(),
    };
    assert!(!g.ended(), "the open ran until the test's limit: {err}");
    assert!(!err.contains("didn't answer"), "an error that blames the network, not the passphrase: {err}");
    eprintln!("wrong passphrase after {:?}: {err}", started.elapsed());
    let _ = peer.finish();
}
