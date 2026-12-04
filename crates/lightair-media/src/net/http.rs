//! An HTTP(S) resource as a seekable [`Source`]: range requests into a read-ahead buffer that
//! grows while reading is sequential. A server that doesn't do ranges is read whole (small
//! files) or as a forward-only stream.

use std::io::{self, Read, Seek, SeekFrom};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use crate::Result;
use crate::demux::Source;

/// A whole response kept in memory when the server can't give ranges.
const WHOLE_LIMIT: u64 = 64 << 20;
const FIRST_CHUNK: u64 = 256 << 10;
const MAX_CHUNK: u64 = 8 << 20;
const RETRIES: usize = 3;

/// The TLS every request uses: rustls with ring, certificates checked by the system's verifier.
fn tls_config() -> ureq::tls::TlsConfig {
    use ureq::tls::{RootCerts, TlsConfig, TlsProvider};
    TlsConfig::builder()
        .provider(TlsProvider::Rustls)
        .root_certs(RootCerts::PlatformVerifier)
        .unversioned_rustls_crypto_provider(Arc::new(rustls::crypto::ring::default_provider()))
        .build()
}

fn agent() -> &'static ureq::Agent {
    static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
    AGENT.get_or_init(|| {
        ureq::Agent::config_builder()
            .tls_config(tls_config())
            .http_status_as_error(false)
            .timeout_connect(Some(Duration::from_secs(10)))
            .timeout_recv_response(Some(Duration::from_secs(30)))
            .timeout_per_read(Some(Duration::from_secs(30)))
            .user_agent("Lightair")
            .build()
            .into()
    })
}

fn other(msg: impl Into<String>) -> io::Error {
    io::Error::other(msg.into())
}

/// One GET (with a byte range when given), retried on network trouble and server errors.
fn request(url: &str, range: Option<(u64, u64)>) -> io::Result<ureq::http::Response<ureq::Body>> {
    let mut last = other("no answer");
    for attempt in 0..RETRIES {
        if attempt > 0 {
            std::thread::sleep(Duration::from_millis(250 << attempt));
        }
        let mut req = agent().get(url);
        if let Some((a, b)) = range {
            req = req.header("Range", format!("bytes={a}-{b}"));
        }
        match req.call() {
            Ok(r) if r.status().as_u16() >= 500 => {
                last = other(format!("HTTP {} from the server", r.status().as_u16()))
            }
            Ok(r) => return Ok(r),
            Err(e) => last = other(e.to_string()),
        }
    }
    Err(last)
}

/// A whole resource into memory, at most `max` bytes (playlists, init segments, segments).
pub fn get_bytes(url: &str, max: u64) -> Result<Vec<u8>> {
    let mut r = request(url, None)?;
    let status = r.status().as_u16();
    if status != 200 {
        return Err(other(format!("HTTP {status} for {url}")).into());
    }
    Ok(r.body_mut().with_config().limit(max).read_to_vec().map_err(|e| other(e.to_string()))?)
}

/// `bytes a-b` of a resource (a segment's byte range).
pub(crate) fn get_range(url: &str, start: u64, len: u64) -> Result<Vec<u8>> {
    if len == 0 {
        return Ok(vec![]);
    }
    let mut r = request(url, Some((start, start.saturating_add(len - 1))))?;
    let status = r.status().as_u16();
    let body =
        r.body_mut().with_config().limit(len + (64 << 20).min(len)).read_to_vec().map_err(|e| other(e.to_string()))?;
    match status {
        206 => Ok(body),
        // a server without ranges sent everything
        200 => Ok(body.get(start as usize..).unwrap_or(&[]).iter().take(len as usize).copied().collect()),
        s => Err(other(format!("HTTP {s} for {url}")).into()),
    }
}

enum Mode {
    /// Range requests work.
    Ranges,
    /// The whole resource is in `buf`.
    Whole,
    /// A forward-only stream.
    Stream(Box<dyn Read + Send>),
}

/// An HTTP(S) URL read with range requests.
pub struct HttpSource {
    url: String,
    len: Option<u64>,
    pos: u64,
    buf: Vec<u8>,
    buf_start: u64,
    chunk: u64,
    mode: Mode,
    /// Where a stream's next byte is.
    stream_pos: u64,
}

impl HttpSource {
    /// Opens the URL: the first request learns the length and whether ranges work.
    pub fn open(url: &str) -> Result<HttpSource> {
        let mut r = request(url, Some((0, FIRST_CHUNK - 1)))?;
        let status = r.status().as_u16();
        let content_range = r.headers().get("content-range").and_then(|v| v.to_str().ok()).map(str::to_owned);
        let content_length =
            r.headers().get("content-length").and_then(|v| v.to_str().ok()).and_then(|v| v.parse::<u64>().ok());
        let mut s = HttpSource {
            url: url.to_string(),
            len: None,
            pos: 0,
            buf: vec![],
            buf_start: 0,
            chunk: FIRST_CHUNK,
            mode: Mode::Ranges,
            stream_pos: 0,
        };
        match status {
            206 => {
                s.len = content_range.as_deref().and_then(|c| c.rsplit('/').next()).and_then(|t| t.trim().parse().ok());
                s.buf = r
                    .body_mut()
                    .with_config()
                    .limit(FIRST_CHUNK + (1 << 20))
                    .read_to_vec()
                    .map_err(|e| other(e.to_string()))?;
            }
            200 => match content_length {
                Some(l) if l <= WHOLE_LIMIT => {
                    s.len = Some(l);
                    s.mode = Mode::Whole;
                    s.buf = r.body_mut().with_config().limit(l + 1).read_to_vec().map_err(|e| other(e.to_string()))?;
                    s.len = Some(s.buf.len() as u64);
                }
                _ => {
                    s.len = content_length;
                    let body = r.into_body();
                    s.mode = Mode::Stream(Box::new(body.into_reader()));
                }
            },
            404 | 410 => return Err(other(format!("HTTP {status}: {url} wasn't found")).into()),
            s => return Err(other(format!("HTTP {s} for {url}")).into()),
        }
        Ok(s)
    }

    /// Fetches the chunk at the position into the buffer.
    fn fetch(&mut self) -> io::Result<()> {
        let start = self.pos;
        if self.len.is_some_and(|l| start >= l) {
            self.buf.clear();
            self.buf_start = start;
            return Ok(());
        }
        // sequential reads grow the chunk, jumps start small again
        let sequential = start == self.buf_start + self.buf.len() as u64 && !self.buf.is_empty();
        self.chunk = if sequential { (self.chunk * 2).min(MAX_CHUNK) } else { FIRST_CHUNK };
        let mut end = start.saturating_add(self.chunk - 1);
        if let Some(l) = self.len {
            end = end.min(l - 1);
        }
        let mut r = request(&self.url, Some((start, end)))?;
        match r.status().as_u16() {
            206 => {
                if self.len.is_none()
                    && let Some(t) = r
                        .headers()
                        .get("content-range")
                        .and_then(|v| v.to_str().ok())
                        .and_then(|c| c.rsplit('/').next())
                {
                    self.len = t.trim().parse().ok();
                }
                self.buf = r
                    .body_mut()
                    .with_config()
                    .limit(self.chunk + (1 << 20))
                    .read_to_vec()
                    .map_err(|e| other(e.to_string()))?;
                self.buf_start = start;
                Ok(())
            }
            416 => {
                self.buf.clear();
                self.buf_start = start;
                self.len = Some(start.min(self.len.unwrap_or(start)));
                Ok(())
            }
            s => Err(other(format!("HTTP {s} for {}", self.url))),
        }
    }
}

impl Read for HttpSource {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        match &mut self.mode {
            Mode::Stream(r) => {
                let n = r.read(out)?;
                self.stream_pos += n as u64;
                self.pos = self.stream_pos;
                return Ok(n);
            }
            Mode::Whole => {
                let start = (self.pos as usize).min(self.buf.len());
                let n = out.len().min(self.buf.len() - start);
                out[..n].copy_from_slice(&self.buf[start..start + n]);
                self.pos += n as u64;
                return Ok(n);
            }
            Mode::Ranges => {}
        }
        let in_buf = self.pos >= self.buf_start && self.pos < self.buf_start + self.buf.len() as u64;
        if !in_buf {
            self.fetch()?;
            if self.buf.is_empty() {
                return Ok(0);
            }
        }
        let off = (self.pos - self.buf_start) as usize;
        let n = out.len().min(self.buf.len() - off);
        out[..n].copy_from_slice(&self.buf[off..off + n]);
        self.pos += n as u64;
        Ok(n)
    }
}

impl Seek for HttpSource {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let target = match to {
            SeekFrom::Start(p) => p as i128,
            SeekFrom::Current(d) => self.pos as i128 + d as i128,
            SeekFrom::End(d) => match self.len {
                Some(l) => l as i128 + d as i128,
                None => {
                    return Err(io::Error::new(io::ErrorKind::Unsupported, "the length of this stream isn't known"));
                }
            },
        };
        if target < 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "seek before the start"));
        }
        let target = target as u64;
        if let Mode::Stream(_) = self.mode {
            if target < self.stream_pos {
                return Err(io::Error::new(io::ErrorKind::Unsupported, "this stream can only be read forward"));
            }
            // skip ahead by reading
            let mut left = target - self.stream_pos;
            let mut sink = [0u8; 16 << 10];
            while left > 0 {
                let take = (left as usize).min(sink.len());
                let n = self.read(&mut sink[..take])?;
                if n == 0 {
                    break;
                }
                left -= n as u64;
            }
            return Ok(self.pos);
        }
        self.pos = target;
        Ok(target)
    }
}

impl Source for HttpSource {
    fn len(&self) -> Option<u64> {
        self.len
    }
}
