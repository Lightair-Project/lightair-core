//! Network inputs: HTTP(S) files read with range requests ([`HttpSource`], a [`crate::demux::Source`]
//! every demuxer reads from), HLS ([`hls`]: master and media playlists, MPEG-TS and fMP4
//! segments, live playlists reloaded), and live streams pulled in real time, each a
//! [`LiveDemuxer`] that connects again when the source comes back:
//!
//! - [`srt`]: SRT as a caller, a listener or in rendezvous, MPEG-TS inside;
//! - [`udp`]: MPEG-TS in UDP datagrams, bare or in RTP, multicast groups joined;
//! - [`rtmp`]: RTMP and RTMPS played (H.264, HEVC, AV1, VP9, AAC, Opus);
//! - [`rtsp`]: RTSP and RTSPS played over TCP (H.264, HEVC, AAC, Opus in RTP).
//!
//! TLS is rustls with ring, certificates checked by the system's verifier, the same as the
//! other crates' HTTP clients.

pub mod hls;
mod http;
mod live;
pub mod rtmp;
mod rtp;
pub mod rtsp;
pub mod srt;
pub mod udp;

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use crate::demux::{self, Demuxer};
use crate::{Error, Result};

pub use http::{HttpSource, get_bytes};
pub use live::LiveDemuxer;

/// The schemes of live inputs (read in real time, never sought).
const LIVE: [&str; 6] = ["srt://", "udp://", "rtp://", "rtmp://", "rtmps://", "rtsp://"];

/// Whether `location` is a live network input this module pulls (SRT, UDP, RTP, RTMP, RTSP).
pub fn is_live(location: &str) -> bool {
    let lower = location.trim_start().to_ascii_lowercase();
    LIVE.iter().any(|s| lower.starts_with(s)) || lower.starts_with("rtsps://")
}

/// Opens a URL or a path as [`open`] does; a live input waits for its source and connects again
/// until `stop` is set (then its reads end, and a wait in opening gives up).
pub fn open_with(location: &str, stop: Arc<AtomicBool>) -> Result<Box<dyn Demuxer>> {
    let lower = location.trim_start().to_ascii_lowercase();
    let location = location.trim();
    let boxed = |d: LiveDemuxer| Box::new(d) as Box<dyn Demuxer>;
    if lower.starts_with("srt://") {
        return srt::open(location, stop).map(boxed);
    }
    if lower.starts_with("udp://") || lower.starts_with("rtp://") {
        return udp::open(location, stop).map(boxed);
    }
    if lower.starts_with("rtmp://") || lower.starts_with("rtmps://") {
        return rtmp::open(location, stop).map(boxed);
    }
    if lower.starts_with("rtsp://") || lower.starts_with("rtsps://") {
        return rtsp::open(location, stop).map(boxed);
    }
    open(location)
}

/// Opens a URL or a local path for reading: an `.m3u8` playlist (by name or by its first line)
/// as HLS, any other HTTP(S) resource through range requests into the demuxer for what it is,
/// a live input ([`is_live`]) as [`open_with`] does (running until dropped), a path as a file.
pub fn open(location: &str) -> Result<Box<dyn Demuxer>> {
    if is_live(location) {
        return open_with(location, Arc::new(AtomicBool::new(false)));
    }
    let is_url = location.starts_with("http://") || location.starts_with("https://");
    let lower = location.to_ascii_lowercase();
    let path_part = lower.split(['?', '#']).next().unwrap_or("");
    if path_part.ends_with(".m3u8") || path_part.ends_with(".m3u") {
        return hls::open(location);
    }
    if is_url {
        let src = HttpSource::open(location)?;
        return demux::open_source(Box::new(src));
    }
    if let Ok(head) = std::fs::read(Path::new(location)).map(|d| d.into_iter().take(7).collect::<Vec<u8>>())
        && head == b"#EXTM3U"
    {
        return hls::open(location);
    }
    demux::open(Path::new(location))
}

fn io_err(msg: impl Into<String>) -> Error {
    Error::Io(std::io::Error::other(msg.into()))
}
