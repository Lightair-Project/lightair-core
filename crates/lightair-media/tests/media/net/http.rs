//! HTTP(S) sources read from a server run in the test: range requests into a read-ahead buffer,
//! a server without ranges read whole, a file whose index is at its end, and a missing file.

use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use lightair_media::SeekMode;

use crate::support::mp4::*;
use crate::support::{open, read_all};

// --------------------------------------------------------------------------------- the server

pub struct Resource {
    pub body: Vec<u8>,
    /// Whether the server does byte ranges (a 206 with `Content-Range`); off, it sends it all.
    pub ranges: bool,
}

/// What a client asked for.
#[derive(Clone, Debug, PartialEq)]
pub struct Hit {
    pub path: String,
    /// The `Range` header's first and last byte, when it had one.
    pub range: Option<(u64, Option<u64>)>,
}

pub type Routes = HashMap<String, Resource>;
type Trigger = Box<dyn FnMut(&mut Routes) + Send>;

struct Shared {
    routes: Mutex<Routes>,
    hits: Mutex<Vec<Hit>>,
    triggers: Mutex<Vec<(String, Trigger)>>,
    sent: AtomicU64,
}

/// A small HTTP/1.1 server on the loopback, one thread for each connection.
pub struct HttpServer {
    pub port: u16,
    shared: Arc<Shared>,
    quit: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl HttpServer {
    pub fn start() -> HttpServer {
        let listener = TcpListener::bind("127.0.0.1:0").expect("a port");
        listener.set_nonblocking(true).expect("non-blocking");
        let port = listener.local_addr().expect("address").port();
        let shared = Arc::new(Shared {
            routes: Mutex::new(HashMap::new()),
            hits: Mutex::new(Vec::new()),
            triggers: Mutex::new(Vec::new()),
            sent: AtomicU64::new(0),
        });
        let quit = Arc::new(AtomicBool::new(false));
        let (s, q) = (shared.clone(), quit.clone());
        let thread = std::thread::spawn(move || {
            let mut handlers: Vec<JoinHandle<()>> = Vec::new();
            while !q.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((tcp, _)) => {
                        let (s, q) = (s.clone(), q.clone());
                        handlers.push(std::thread::spawn(move || {
                            let _ = handle(tcp, &s, &q);
                        }));
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => std::thread::sleep(Duration::from_millis(2)),
                    Err(_) => break,
                }
            }
            for h in handlers {
                let _ = h.join();
            }
        });
        HttpServer { port, shared, quit, thread: Some(thread) }
    }

    pub fn serve(&self, path: &str, body: Vec<u8>, ranges: bool) {
        self.shared.routes.lock().unwrap().insert(path.to_string(), Resource { body, ranges });
    }

    /// Runs `f` on the routes when `path` is asked for (before it is answered).
    pub fn when_requested(&self, path: &str, f: impl FnMut(&mut Routes) + Send + 'static) {
        self.shared.triggers.lock().unwrap().push((path.to_string(), Box::new(f)));
    }

    pub fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }

    pub fn hits(&self) -> Vec<Hit> {
        self.shared.hits.lock().unwrap().clone()
    }

    /// Body bytes sent so far.
    pub fn sent(&self) -> u64 {
        self.shared.sent.load(Ordering::SeqCst)
    }
}

impl Drop for HttpServer {
    fn drop(&mut self) {
        self.quit.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn handle(mut tcp: TcpStream, s: &Shared, quit: &AtomicBool) -> io::Result<()> {
    tcp.set_nonblocking(false)?;
    tcp.set_read_timeout(Some(Duration::from_millis(20)))?;
    let mut buf: Vec<u8> = Vec::new();
    loop {
        let end = loop {
            if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break i;
            }
            if quit.load(Ordering::SeqCst) {
                return Ok(());
            }
            let mut tmp = [0u8; 4096];
            match tcp.read(&mut tmp) {
                Ok(0) => return Ok(()),
                Ok(n) => buf.extend_from_slice(&tmp[..n]),
                Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {}
                Err(e) => return Err(e),
            }
        };
        let head = String::from_utf8_lossy(&buf[..end]).into_owned();
        buf.drain(..end + 4);
        let mut lines = head.lines();
        let target = lines.next().unwrap_or("").split(' ').nth(1).unwrap_or("/").to_string();
        let path = target.split('?').next().unwrap_or("/").to_string();
        let range = lines
            .filter_map(|l| l.split_once(':'))
            .find(|(k, _)| k.eq_ignore_ascii_case("range"))
            .and_then(|(_, v)| v.trim().strip_prefix("bytes="))
            .and_then(|v| {
                let (a, b) = v.split_once('-')?;
                Some((a.parse::<u64>().ok()?, b.parse::<u64>().ok()))
            });
        s.hits.lock().unwrap().push(Hit { path: path.clone(), range });
        {
            let mut triggers = s.triggers.lock().unwrap();
            let mut routes = s.routes.lock().unwrap();
            for (p, f) in triggers.iter_mut() {
                if *p == path {
                    f(&mut routes);
                }
            }
        }
        let routes = s.routes.lock().unwrap();
        let Some(r) = routes.get(&path) else {
            tcp.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n")?;
            continue;
        };
        let total = r.body.len() as u64;
        let out = match range {
            Some((a, b)) if r.ranges => {
                if a >= total {
                    format!("HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{total}\r\nContent-Length: 0\r\n\r\n")
                        .into_bytes()
                } else {
                    let b = b.unwrap_or(total - 1).min(total - 1);
                    let body = &r.body[a as usize..=b as usize];
                    s.sent.fetch_add(body.len() as u64, Ordering::SeqCst);
                    let mut out = format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {a}-{b}/{total}\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\n\r\n",
                        body.len()
                    )
                    .into_bytes();
                    out.extend_from_slice(body);
                    out
                }
            }
            _ => {
                s.sent.fetch_add(total, Ordering::SeqCst);
                let mut out = format!("HTTP/1.1 200 OK\r\nContent-Length: {total}\r\n\r\n").into_bytes();
                out.extend_from_slice(&r.body);
                out
            }
        };
        drop(routes);
        tcp.write_all(&out)?;
    }
}

// ----------------------------------------------------------------------------------- the tests

/// 30 pictures of 100 kB, 3 MB in all, its index (`moov`) after the pictures.
fn big_mp4() -> Mp4 {
    let samples: Vec<Smp> = (0..30).map(|_| Smp::new(100).size(100_000).cts(0)).collect();
    Mp4::new(vec![Trk::video(1, 1000, video_entry(b"jpeg", 64, 48, 24, &[]), samples)])
}

#[test]
fn a_file_over_http_reads_the_packets_it_reads_from_disk_even_with_its_index_at_the_end() {
    let bytes = big_mp4().build_moov_last();
    let server = HttpServer::start();
    server.serve("/clip.mp4", bytes.clone(), true);
    let mut remote = lightair_media::net::open(&server.url("/clip.mp4")).expect("opens");
    let mut local = open(bytes);
    assert_eq!(remote.tracks()[0].codec, local.tracks()[0].codec);
    assert_eq!(read_all(&mut *remote), read_all(&mut *local));
}

#[test]
fn seeking_in_a_file_over_http_asks_for_the_part_it_needs() {
    let bytes = big_mp4().build_moov_last();
    let total = bytes.len() as u64;
    let server = HttpServer::start();
    server.serve("/clip.mp4", bytes.clone(), true);
    let mut remote = lightair_media::net::open(&server.url("/clip.mp4")).expect("opens");
    let mut local = open(bytes);
    // frame 25 of 30 is shown at 2500 ms
    let at = remote.seek(0, 2500, SeekMode::SyncBefore).expect("seeks");
    assert_eq!(at, local.seek(0, 2500, SeekMode::SyncBefore).expect("seeks"));
    assert_eq!(remote.read().expect("reads"), local.read().expect("reads"));
    assert_eq!(remote.read().expect("reads"), local.read().expect("reads"));
    // the index was found at the end, and the picture where it is: not the file from its start
    let ranges: Vec<_> = server.hits().iter().filter_map(|h| h.range).collect();
    assert!(ranges.iter().any(|(a, _)| *a > total / 2), "no request for the second half: {ranges:?}");
    assert!(server.sent() < total / 2, "{} of {total} bytes were downloaded to read two pictures", server.sent());
}

#[test]
fn a_server_that_cannot_do_ranges_is_read_whole_and_gives_the_same_packets() {
    let bytes = big_mp4().build();
    let server = HttpServer::start();
    server.serve("/clip.mp4", bytes.clone(), false);
    let mut remote = lightair_media::net::open(&server.url("/clip.mp4")).expect("opens");
    let mut local = open(bytes);
    // seeking still works: it is on what was downloaded
    assert_eq!(
        remote.seek(0, 2500, SeekMode::SyncBefore).expect("seeks"),
        local.seek(0, 2500, SeekMode::SyncBefore).expect("seeks")
    );
    assert_eq!(read_all(&mut *remote), read_all(&mut *local));
    let n = server.hits().len();
    assert_eq!(n, 1, "the file was asked for {n} times: {:?}", server.hits());
}

#[test]
fn a_file_the_server_does_not_have_is_an_error_that_names_the_problem() {
    let server = HttpServer::start();
    let err = match lightair_media::net::open(&server.url("/nothing.mp4")) {
        Ok(_) => panic!("a missing file opened"),
        Err(e) => e.to_string(),
    };
    assert!(err.contains("404"), "{err}");
}
