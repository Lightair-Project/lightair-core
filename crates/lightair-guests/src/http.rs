//! Just enough HTTP/1.1 for the joining page and its signalling, with hard limits: a request's
//! head is at most [`MAX_HEAD`] bytes and its body at most [`MAX_BODY`] (an SDP offer fits
//! many times over); anything larger, malformed or slow is dropped.

use std::io::{self, Read, Write};

/// The most a request's head may take.
pub(crate) const MAX_HEAD: usize = 8 << 10;
/// The most a request's body may take (an offer is a few KB).
pub(crate) const MAX_BODY: usize = 32 << 10;

pub(crate) struct Request {
    pub method: String,
    pub path: String,
    headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    close: bool,
}

impl Request {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }

    pub fn keep_alive(&self) -> bool {
        !self.close
    }
}

/// Why a request wasn't read.
pub(crate) enum Bad {
    /// The connection ended or timed out between requests.
    Closed,
    /// Too large or malformed: answered with this status, then closed.
    Refuse(u16),
}

impl From<io::Error> for Bad {
    fn from(_: io::Error) -> Bad {
        Bad::Closed
    }
}

/// The next request on the connection.
pub(crate) fn read_request(stream: &mut impl Read) -> Result<Request, Bad> {
    let mut buf: Vec<u8> = Vec::with_capacity(2048);
    let mut chunk = [0u8; 2048];
    loop {
        let n = stream.read(&mut chunk)?;
        if n == 0 {
            return Err(Bad::Closed);
        }
        buf.extend_from_slice(&chunk[..n]);
        let mut headers = [httparse::EMPTY_HEADER; 32];
        let mut req = httparse::Request::new(&mut headers);
        match req.parse(&buf) {
            Ok(httparse::Status::Complete(head)) => {
                let headers: Vec<(String, String)> = req
                    .headers
                    .iter()
                    .map(|h| (h.name.to_string(), String::from_utf8_lossy(h.value).trim().to_string()))
                    .collect();
                let mut r = Request {
                    method: req.method.unwrap_or("GET").to_string(),
                    path: req.path.unwrap_or("/").to_string(),
                    close: req.version == Some(0),
                    headers,
                    body: vec![],
                };
                if let Some(c) = r.header("connection") {
                    r.close = c.eq_ignore_ascii_case("close");
                }
                if r.header("transfer-encoding").is_some() {
                    return Err(Bad::Refuse(411));
                }
                let length: usize = match r.header("content-length") {
                    Some(v) => v.parse().map_err(|_| Bad::Refuse(400))?,
                    None => 0,
                };
                if length > MAX_BODY {
                    return Err(Bad::Refuse(413));
                }
                let mut body = buf.split_off(head);
                if body.len() > length {
                    // pipelining isn't supported: a request is answered before the next is sent
                    return Err(Bad::Refuse(400));
                }
                if body.len() < length {
                    let missing = length - body.len();
                    let at = body.len();
                    body.resize(length, 0);
                    stream.read_exact(&mut body[at..at + missing])?;
                }
                r.body = body;
                return Ok(r);
            }
            Ok(httparse::Status::Partial) if buf.len() < MAX_HEAD => continue,
            Ok(httparse::Status::Partial) => return Err(Bad::Refuse(431)),
            Err(_) => return Err(Bad::Refuse(400)),
        }
    }
}

/// Headers every answer carries: nothing cached, framed or sniffed, no referrer sent on.
const SAFE: &str = "Cache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nX-Frame-Options: DENY\r\nReferrer-Policy: no-referrer\r\nCross-Origin-Opener-Policy: same-origin\r\nCross-Origin-Resource-Policy: same-origin\r\n";

/// The page's own rules (the guests protocol §7): only its own script, style and connections
/// (its socket on this server, and the host's storage when guests' recordings go there), the
/// camera and microphone for this page alone.
pub(crate) fn page_policy(host: Option<&str>, upload_origin: Option<&str>) -> String {
    // the Host the page was asked for, if it's a plain host[:port]
    let host = host.filter(|h| {
        !h.is_empty() && h.len() <= 255 && h.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':' | '[' | ']'))
    });
    let mut connect = "'self'".to_string();
    if let Some(h) = host {
        connect.push_str(&format!(" wss://{h}"));
    }
    if let Some(o) = upload_origin {
        connect.push(' ');
        connect.push_str(o);
    }
    format!(
        "Content-Security-Policy: default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self' blob: data:; media-src 'self' blob: mediastream:; connect-src {connect}; worker-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'\r\n\
         Permissions-Policy: camera=(self), microphone=(self), display-capture=(self), speaker-selection=(self), screen-wake-lock=(self), compute-pressure=(self), geolocation=(), payment=(), usb=()\r\n\
         X-Robots-Tag: noindex, nofollow\r\n"
    )
}

/// Writes an answer. `extra` is more header lines, each ending in CRLF.
pub(crate) fn respond(
    stream: &mut impl Write,
    status: u16,
    kind: &str,
    body: &[u8],
    extra: &str,
    keep_alive: bool,
) -> io::Result<()> {
    let reason = match status {
        200 => "OK",
        201 => "Created",
        204 => "No Content",
        302 => "Found",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        410 => "Gone",
        411 => "Length Required",
        413 => "Payload Too Large",
        415 => "Unsupported Media Type",
        429 => "Too Many Requests",
        431 => "Request Header Fields Too Large",
        503 => "Service Unavailable",
        _ => "Error",
    };
    let connection = if keep_alive { "keep-alive" } else { "close" };
    let content_type = if kind.is_empty() { String::new() } else { format!("Content-Type: {kind}\r\n") };
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\n{content_type}Content-Length: {}\r\nConnection: {connection}\r\n{SAFE}{extra}\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes())?;
    stream.write_all(body)?;
    stream.flush()
}
