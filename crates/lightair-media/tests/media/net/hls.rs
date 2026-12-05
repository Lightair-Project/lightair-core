//! HLS from a server run in the test: the variant chosen from a master playlist, segments of
//! MPEG-TS joined on the playlist's timeline whatever clocks they carry, and a live playlist that
//! grows and then ends, or stops growing.

use lightair_media::net::hls::{HlsDemuxer, Options};
use lightair_media::packet::TrackKind;
use lightair_media::{Demuxer, Packet};

use super::http::HttpServer;
use super::kit::*;
use crate::support::ts::*;
use crate::support::{of_track, read_all};

/// A segment of five pictures (a key frame first) tagged from `tag`, whose own clock reads as
/// picture number `clock` would, with the sound between them.
fn segment(tag: usize, clock: usize) -> Vec<u8> {
    let mut mux = Mux::new();
    mux.psi(&[h264(VIDEO_PID), aac(AUDIO_PID)]);
    add_pictures_at(&mut mux, tag, clock, 5, 5);
    mux.out
}

/// Five pictures of 40 ms.
const SEGMENT_S: &str = "0.2";

fn media_playlist(names: &[String], ended: bool) -> Vec<u8> {
    let mut p = String::from("#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:1\n#EXT-X-MEDIA-SEQUENCE:0\n");
    for n in names {
        p += &format!("#EXTINF:{SEGMENT_S},\n{n}\n");
    }
    if ended {
        p += "#EXT-X-ENDLIST\n";
    }
    p.into_bytes()
}

/// A quality's segments (tags from `tag`), each with a clock of its own: the first at the
/// start, the second a long way ahead, the third back near zero.
fn serve_variant(server: &HttpServer, name: &str, tag: usize) {
    let clocks = [0usize, 90_000, 3];
    let mut names = Vec::new();
    for (i, clock) in clocks.iter().enumerate() {
        let n = format!("{name}{i}.ts");
        server.serve(&format!("/{n}"), segment(tag + i * 5, *clock), true);
        names.push(n);
    }
    server.serve(&format!("/{name}.m3u8"), media_playlist(&names, true), true);
}

fn tags(d: &dyn Demuxer, packets: &[Packet]) -> Vec<u8> {
    packets.iter().filter(|p| d.tracks()[p.track].kind == TrackKind::Video).map(|p| p.data[p.data.len() - 4]).collect()
}

/// The video's times in nanoseconds.
fn video_times(d: &dyn Demuxer, packets: &[Packet]) -> Vec<i64> {
    packets
        .iter()
        .filter(|p| d.tracks()[p.track].kind == TrackKind::Video)
        .map(|p| d.tracks()[p.track].timebase.to_ns(p.pts))
        .collect()
}

#[test]
fn segments_with_clocks_of_their_own_are_joined_on_the_playlists_timeline() {
    let server = HttpServer::start();
    serve_variant(&server, "main", 0);
    let mut d = lightair_media::net::open(&server.url("/main.m3u8")).expect("opens");
    assert_eq!(d.duration_ns(), Some(600_000_000), "three segments of 0.2 s");
    let packets = read_all(&mut *d);
    assert_eq!(tags(&*d, &packets), (0..15).collect::<Vec<u8>>(), "every picture, in order");
    for (k, t) in video_times(&*d, &packets).iter().enumerate() {
        assert!((t - k as i64 * 40_000_000).abs() < 20_000, "picture {k} is at {t} ns");
    }
    // the sound of each segment is there as well
    let audio_in_segments: usize = [(0, 0), (5, 90_000), (10, 3)]
        .iter()
        .map(|(tag, clock)| {
            let (fd, fp) = from_file(&segment(*tag, *clock));
            of_kind(&*fd, &fp, TrackKind::Audio).len()
        })
        .sum();
    let audio = packets.iter().filter(|p| d.tracks()[p.track].kind == TrackKind::Audio).count();
    assert_eq!(audio, audio_in_segments);
    // times never go back anywhere
    for track in 0..d.tracks().len() {
        let t: Vec<i64> = of_track(&packets, track).iter().map(|p| p.dts).collect();
        assert!(t.windows(2).all(|w| w[0] <= w[1]), "track {track}: {t:?}");
    }
}

fn master() -> Vec<u8> {
    "#EXTM3U\n\
     #EXT-X-STREAM-INF:BANDWIDTH=500000,RESOLUTION=640x360\nlow.m3u8\n\
     #EXT-X-STREAM-INF:BANDWIDTH=4000000,RESOLUTION=1920x1080\nhigh.m3u8\n\
     #EXT-X-STREAM-INF:BANDWIDTH=1500000,RESOLUTION=1280x720\nmid.m3u8\n"
        .as_bytes()
        .to_vec()
}

#[test]
fn a_master_playlist_gives_the_best_variant_or_the_best_within_a_limit() {
    let server = HttpServer::start();
    serve_variant(&server, "low", 0);
    serve_variant(&server, "mid", 50);
    serve_variant(&server, "high", 100);
    server.serve("/master.m3u8", master(), true);

    let mut d = lightair_media::net::open(&server.url("/master.m3u8")).expect("opens");
    let packets = read_all(&mut *d);
    let first = tags(&*d, &packets);
    assert_eq!(first, (100..115).collect::<Vec<u8>>(), "the highest bandwidth");
    assert!(server.hits().iter().all(|h| !h.path.starts_with("/low") && !h.path.starts_with("/mid")));

    let mut d =
        HlsDemuxer::open(&server.url("/master.m3u8"), Options { max_bandwidth: Some(2_000_000) }).expect("opens");
    let packets = read_all(&mut d);
    assert_eq!(tags(&d, &packets), (50..65).collect::<Vec<u8>>(), "the best that fits in 2 Mbit/s");

    let mut d = HlsDemuxer::open(&server.url("/master.m3u8"), Options { max_bandwidth: Some(100) }).expect("opens");
    let packets = read_all(&mut d);
    assert_eq!(tags(&d, &packets), (0..15).collect::<Vec<u8>>(), "when nothing fits, the lowest");
}

#[test]
fn a_live_playlist_is_reloaded_and_the_stream_ends_with_its_end_marker() {
    let server = HttpServer::start();
    let names: Vec<String> = (0..3).map(|i| format!("live{i}.ts")).collect();
    for (i, n) in names.iter().enumerate() {
        server.serve(&format!("/{n}"), segment(i * 5, i * 5), true);
    }
    // two segments to start with, no end marker: live. The third arrives, and the end marker
    // with it, once the second has been asked for.
    server.serve("/live.m3u8", media_playlist(&names[..2], false), true);
    let all = names.clone();
    server.when_requested("/live1.ts", move |routes| {
        let r = routes.get_mut("/live.m3u8").expect("the playlist");
        r.body = media_playlist(&all, true);
    });
    let mut d = lightair_media::net::open(&server.url("/live.m3u8")).expect("opens");
    assert_eq!(d.duration_ns(), None, "a live stream has no length yet");
    let packets = read_all(&mut *d);
    assert_eq!(tags(&*d, &packets), (0..15).collect::<Vec<u8>>(), "the segment that came later is read, then the end");
    let times = video_times(&*d, &packets);
    assert!(times.windows(2).all(|w| w[1] - w[0] > 0 && (w[1] - w[0] - 40_000_000).abs() < 20_000), "{times:?}");
}

#[test]
#[ignore = "slow: a live playlist that stops growing is given up on after 13 s"]
fn a_live_playlist_that_stops_growing_ends() {
    let server = HttpServer::start();
    let names: Vec<String> = (0..2).map(|i| format!("stall{i}.ts")).collect();
    for (i, n) in names.iter().enumerate() {
        server.serve(&format!("/{n}"), segment(i * 5, i * 5), true);
    }
    server.serve("/stall.m3u8", media_playlist(&names, false), true);
    let mut d = lightair_media::net::open(&server.url("/stall.m3u8")).expect("opens");
    let packets = read_all(&mut *d);
    assert_eq!(tags(&*d, &packets), (0..10).collect::<Vec<u8>>());
}
