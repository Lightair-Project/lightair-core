//! A live input whose source stops and comes back is one timeline, and it ends when told to.

use std::sync::mpsc;
use std::time::{Duration, Instant};

use lightair_media::packet::TrackKind;

use super::kit::*;
use super::rtmp::{Amf, Event, RtmpServer, avc_frame, avc_header, slice};
use super::srt::Peer;
use super::udp::{sender_to, wait_until_bound};

/// The tag of a picture the RTMP script sends: the byte after its one NAL unit's header.
fn rtmp_tag(data: &[u8]) -> u8 {
    data[5]
}

/// The tag of a picture in the TS clips: the byte after the slice NAL unit's header, the last
/// NAL unit in the access unit.
fn ts_tag(data: &[u8]) -> u8 {
    data[data.len() - 4]
}

fn assert_rising(packets: &[lightair_media::Packet]) {
    let mut last: std::collections::HashMap<usize, (i64, i64)> = Default::default();
    for (n, p) in packets.iter().enumerate() {
        if let Some((pts, dts)) = last.insert(p.track, (p.pts, p.dts)) {
            assert!(p.pts > pts, "packet {n} (track {}): time {} doesn't pass {pts}", p.track, p.pts);
            assert!(p.dts > dts, "packet {n} (track {}): decode time {} doesn't pass {dts}", p.track, p.dts);
        }
    }
}

/// An RTMP server whose first connection plays frames `0..n` (tags 0.. and times from 0) and
/// hangs up, and whose second plays the same, its first two pictures not key frames (a
/// publisher that came back in the middle of a group of pictures) and its tags from 100.
fn restarting_server(n: usize) -> RtmpServer {
    RtmpServer::start(move |session, c| {
        c.metadata(vec![("videocodecid", Amf::Num(7.0))])?;
        c.video(0, &avc_header())?;
        for i in 0..n {
            let (tag, key) =
                if session == 0 { (i as u8, i % 5 == 0) } else { (100 + i as u8, i >= 2 && (i - 2) % 5 == 0) };
            c.video(40 * i as u32, &avc_frame(key, 0, &slice(key, tag, 30)))?;
        }
        if session == 0 {
            return Ok(()); // hangs up
        }
        c.listen();
        Ok(())
    })
}

#[test]
fn a_stream_that_stops_and_starts_again_is_one_timeline_that_resumes_at_a_key_frame() {
    let g = Guard::new();
    let server = restarting_server(10);
    let mut d = lightair_media::net::open_with(&server.url("live/cam"), g.stop()).expect("the input opens");
    // all of the first connection's pictures, then the second's from its first key frame
    let got = read_until(&mut *d, |p| p.len() >= 10 + 8);
    let tags: Vec<u8> = got.iter().map(|p| rtmp_tag(&p.data)).collect();
    assert_eq!(tags[..10], (0..10).collect::<Vec<u8>>()[..], "the first connection's pictures");
    assert_eq!(tags[10..], (102..110).collect::<Vec<u8>>()[..], "the second's, from its first key frame");
    assert!(got[10].keyframe);
    assert_rising(&got);
    // what the user sees of the gap: the clock goes on from where it was
    assert!(got[10].pts > got[9].pts);
}

#[test]
fn stopping_ends_a_blocked_read_at_once() {
    let g = Guard::new();
    // one picture, then nothing and no hang-up
    let server = RtmpServer::start(|_, c| {
        c.metadata(vec![("videocodecid", Amf::Num(7.0))])?;
        c.video(0, &avc_header())?;
        c.video(0, &avc_frame(true, 0, &slice(true, 1, 30)))?;
        c.listen();
        Ok(())
    });
    let mut d = lightair_media::net::open_with(&server.url("live/cam"), g.stop()).expect("the input opens");
    let (tx, rx) = mpsc::channel();
    let reader = std::thread::spawn(move || {
        let mut n = 0;
        while let Some(_p) = d.read().expect("a live input doesn't fail") {
            n += 1;
            let _ = tx.send(());
        }
        n
    });
    rx.recv_timeout(Duration::from_secs(10)).expect("the picture comes");
    // the reader is now waiting for more
    let at = Instant::now();
    g.end();
    let n = reader.join().expect("the reader ends");
    assert_eq!(n, 1);
    assert!(at.elapsed() < Duration::from_millis(1500), "the read took {:?} to notice the stop", at.elapsed());
    drop(server);
}

#[test]
fn stopping_gives_up_a_wait_for_a_source_that_never_comes() {
    // an SRT listener and a UDP port nobody sends to, and an RTMP server that says nothing
    let g = Guard::new();
    let srt = open_live(&format!("srt://:{}?mode=listener", free_udp_port()), &g.stop());
    let port = free_udp_port();
    let udp = open_live(&format!("udp://127.0.0.1:{port}"), &g.stop());
    wait_until_bound(&sender_to(port));
    let silent = RtmpServer::start(|_, c| {
        c.listen();
        Ok(())
    });
    let rtmp = open_live(&silent.url("live/cam"), &g.stop());
    // the RTMP client has said play: it is waiting for pictures
    while !matches!(silent.events.recv_timeout(Duration::from_secs(10)).expect("the client plays"), Event::Play { .. })
    {
    }
    let at = Instant::now();
    g.end();
    for (what, open) in [("SRT", srt), ("UDP", udp), ("RTMP", rtmp)] {
        let r = open.join().expect("thread");
        assert!(r.is_err(), "{what}: a source that never came was opened");
    }
    assert!(at.elapsed() < Duration::from_millis(1500), "the waits took {:?} to give up", at.elapsed());
}

#[test]
fn an_srt_sender_that_leaves_and_a_new_one_that_calls_are_one_timeline_from_a_key_frame() {
    let g = Guard::new();
    let port = free_udp_port();
    let opened = open_live(&format!("srt://:{port}?mode=listener"), &g.stop());
    // the first sender's pictures are tagged 100..; the second one starts its clock over and its
    // tags at 0
    let first = Peer::send(ts_clip(100, 12, 6), port, true, None);
    let mut d = opened.join().expect("thread").expect("the input opens");
    let kinds: Vec<TrackKind> = d.tracks().iter().map(|t| t.kind).collect();
    let mut got = Vec::new();
    let mut seen = 0;
    while seen < 10 {
        let p = d.read().expect("reads").expect("the input goes on");
        seen += (kinds[p.track] == TrackKind::Video) as usize;
        got.push(p);
    }
    first.finish().expect("the first sender's connection worked");
    let second = Peer::send(ts_clip(0, 12, 6), port, true, None);
    let mut second_pictures = 0;
    while second_pictures < 4 {
        let p = d.read().expect("reads").expect("the input goes on");
        if kinds[p.track] == TrackKind::Video && ts_tag(&p.data) < 100 {
            second_pictures += 1;
            if second_pictures == 1 {
                assert!(p.keyframe, "the second stream's first picture");
            }
        }
        got.push(p);
    }
    assert_rising(&got);
    second.finish().expect("the second sender's connection worked");
}
