//! Network inputs: HTTP(S) files read with range requests ([`HttpSource`], a [`crate::demux::Source`]
//! every demuxer reads from), and HLS ([`hls`]: master and media playlists, MPEG-TS and fMP4
//! segments, live playlists reloaded).
//!
//! TLS is rustls with ring, certificates checked by the system's verifier, the same as the
//! other crates' HTTP clients.

pub mod hls;
mod http;

use std::path::Path;

use crate::demux::{self, Demuxer};
use crate::{Error, Result};

pub use http::{HttpSource, get_bytes};

/// Opens a URL or a local path for reading: an `.m3u8` playlist (by name or by its first line)
/// as HLS, any other HTTP(S) resource through range requests into the demuxer for what it is,
/// a path as a file.
pub fn open(location: &str) -> Result<Box<dyn Demuxer>> {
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
