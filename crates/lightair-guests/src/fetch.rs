//! Just enough of an HTTPS client for lightair.app's socket, the relay's login API and the host's
//! storage: TLS through the system's trust settings (rustls with the platform verifier), one
//! request per connection, bounded answers. Plain `http://` and `ws://` only to this computer
//! itself (a stand-in for testing); never to anywhere else.

use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

/// The most an answer may be (a manifest, a piece of a recording, a login).
const MOST_ANSWER: usize = 16 << 20;
const TIMEOUT: Duration = Duration::from_secs(20);

/// TLS as the system trusts it.
pub(crate) fn tls() -> Result<Arc<rustls::ClientConfig>, String> {
    static CONFIG: OnceLock<Result<Arc<rustls::ClientConfig>, String>> = OnceLock::new();
    CONFIG
        .get_or_init(|| {
            let provider = Arc::new(rustls::crypto::ring::default_provider());
            let verifier = rustls_platform_verifier::Verifier::new(provider.clone()).map_err(|e| e.to_string())?;
            let config = rustls::ClientConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .map_err(|e| e.to_string())?
                .dangerous()
                .with_custom_certificate_verifier(Arc::new(verifier))
                .with_no_client_auth();
            Ok(Arc::new(config))
        })
        .clone()
}

/// A URL's parts: whether it's encrypted, its host, port and path (with query).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Url {
    pub secure: bool,
    pub host: String,
    pub port: u16,
    pub path: String,
}

impl Url {
    /// `https://`, `wss://`, or `http://` and `ws://` to this computer only.
    pub fn parse(url: &str) -> Result<Url, String> {
        let (secure, rest) = if let Some(r) = url.strip_prefix("https://").or_else(|| url.strip_prefix("wss://")) {
            (true, r)
        } else if let Some(r) = url.strip_prefix("http://").or_else(|| url.strip_prefix("ws://")) {
            (false, r)
        } else {
            return Err("not an https address".into());
        };
        let (authority, path) = match rest.find('/') {
            Some(i) => (&rest[..i], &rest[i..]),
            None => (rest, "/"),
        };
        if authority.contains('@') || authority.is_empty() {
            return Err("a bad address".into());
        }
        let (host, port) = if let Some(h) = authority.strip_prefix('[') {
            let (h, rest) = h.split_once(']').ok_or("a bad address")?;
            (h.to_string(), rest.strip_prefix(':').map(|p| p.parse::<u16>()).transpose().map_err(|_| "a bad port")?)
        } else {
            match authority.rsplit_once(':') {
                Some((h, p)) => (h.to_string(), Some(p.parse::<u16>().map_err(|_| "a bad port")?)),
                None => (authority.to_string(), None),
            }
        };
        let u = Url { secure, port: port.unwrap_or(if secure { 443 } else { 80 }), host, path: path.to_string() };
        if !u.secure && !u.loopback() {
            return Err("plain http only to this computer".into());
        }
        Ok(u)
    }

    pub fn loopback(&self) -> bool {
        matches!(self.host.as_str(), "localhost" | "127.0.0.1" | "::1")
    }

    /// `host` or `host:port` as a Host header says it.
    pub fn authority(&self) -> String {
        let host = if self.host.contains(':') { format!("[{}]", self.host) } else { self.host.clone() };
        if self.port == if self.secure { 443 } else { 80 } { host } else { format!("{host}:{}", self.port) }
    }
}

/// A connection, encrypted or (to this computer) not.
pub(crate) enum Conn {
    Tls(Box<rustls::StreamOwned<rustls::ClientConnection, TcpStream>>),
    Plain(TcpStream),
}

impl Read for Conn {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Conn::Tls(s) => s.read(buf),
            Conn::Plain(s) => s.read(buf),
        }
    }
}

impl Write for Conn {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            Conn::Tls(s) => s.write(buf),
            Conn::Plain(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Conn::Tls(s) => s.flush(),
            Conn::Plain(s) => s.flush(),
        }
    }
}

/// Connects to `url`'s host: the connection and a clone of its socket (for timeouts).
pub(crate) fn connect(url: &Url) -> Result<(Conn, TcpStream), String> {
    let addr = (url.host.as_str(), url.port)
        .to_socket_addrs()
        .map_err(|e| e.to_string())?
        .next()
        .ok_or("the address didn't resolve")?;
    let tcp = TcpStream::connect_timeout(&addr, Duration::from_secs(10)).map_err(|e| e.to_string())?;
    let _ = tcp.set_nodelay(true);
    tcp.set_read_timeout(Some(TIMEOUT)).map_err(|e| e.to_string())?;
    tcp.set_write_timeout(Some(TIMEOUT)).map_err(|e| e.to_string())?;
    let socket = tcp.try_clone().map_err(|e| e.to_string())?;
    if !url.secure {
        return Ok((Conn::Plain(tcp), socket));
    }
    let name = rustls::pki_types::ServerName::try_from(url.host.clone()).map_err(|e| e.to_string())?;
    let conn = rustls::ClientConnection::new(tls()?, name).map_err(|e| e.to_string())?;
    Ok((Conn::Tls(Box::new(rustls::StreamOwned::new(conn, tcp))), socket))
}

/// An HTTP answer.
pub(crate) struct Response {
    pub status: u16,
    pub body: Vec<u8>,
}

/// One request (`Connection: close`); `headers` are lines without CRLF.
pub(crate) fn request(method: &str, url: &str, headers: &[(&str, &str)], body: &[u8]) -> Result<Response, String> {
    let u = Url::parse(url)?;
    let (mut conn, _) = connect(&u)?;
    let mut head = format!(
        "{method} {} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\nContent-Length: {}\r\nUser-Agent: Lightair\r\n",
        u.path,
        u.authority(),
        body.len()
    );
    for (k, v) in headers {
        if k.contains(['\r', '\n']) || v.contains(['\r', '\n']) {
            return Err("a bad header".into());
        }
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");
    conn.write_all(head.as_bytes()).and_then(|_| conn.write_all(body)).and_then(|_| conn.flush()).map_err(|e| e.to_string())?;
    let mut raw = Vec::new();
    let mut buf = [0u8; 16 << 10];
    loop {
        match conn.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                raw.extend_from_slice(&buf[..n]);
                if raw.len() > MOST_ANSWER + (64 << 10) {
                    return Err("the answer was too large".into());
                }
            }
            // a peer closing without TLS's close notification: what came is the answer
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
            Err(e) => return Err(e.to_string()),
        }
    }
    let mut headers = [httparse::EMPTY_HEADER; 64];
    let mut res = httparse::Response::new(&mut headers);
    let at = match res.parse(&raw).map_err(|e| e.to_string())? {
        httparse::Status::Complete(at) => at,
        httparse::Status::Partial => return Err("an incomplete answer".into()),
    };
    let status = res.code.unwrap_or(0);
    let chunked = res
        .headers
        .iter()
        .any(|h| h.name.eq_ignore_ascii_case("transfer-encoding") && String::from_utf8_lossy(h.value).contains("chunked"));
    let length = res
        .headers
        .iter()
        .find(|h| h.name.eq_ignore_ascii_case("content-length"))
        .and_then(|h| std::str::from_utf8(h.value).ok()?.trim().parse::<usize>().ok());
    let rest = &raw[at..];
    let body = if chunked {
        dechunk(rest)?
    } else {
        match length {
            Some(n) if n <= rest.len() => rest[..n].to_vec(),
            Some(_) => return Err("the answer was cut short".into()),
            None => rest.to_vec(),
        }
    };
    Ok(Response { status, body })
}

fn dechunk(mut rest: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    loop {
        let line_end = rest.windows(2).position(|w| w == b"\r\n").ok_or("a bad chunk")?;
        let size_text = std::str::from_utf8(&rest[..line_end]).map_err(|_| "a bad chunk")?;
        let size = usize::from_str_radix(size_text.split(';').next().unwrap_or("").trim(), 16).map_err(|_| "a bad chunk")?;
        rest = &rest[line_end + 2..];
        if size == 0 {
            return Ok(out);
        }
        if rest.len() < size + 2 || out.len() + size > MOST_ANSWER {
            return Err("a bad chunk".into());
        }
        out.extend_from_slice(&rest[..size]);
        rest = &rest[size + 2..];
    }
}
