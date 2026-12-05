//! SRT in: `srt://host:port` as a caller (the default), `srt://:port` or `?mode=listener` waiting
//! for a sender, `?mode=rendezvous`; `passphrase` (with `pbkeylen` 16, 24 or 32), `streamid`,
//! `latency` (microseconds, as other programs' SRT URLs give it; a value under 1000 is taken as
//! milliseconds). The payload is an MPEG transport stream, read by Lightair's TS demuxer as it
//! comes.
//!
//! SRT itself is the `srt-tokio` crate, the stack Lightair sends SRT with, run on a thread of its
//! own for each connection.

use std::net::{SocketAddr, ToSocketAddrs};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use futures::StreamExt;
use srt_tokio::SrtSocket;

use super::live::{self, CONNECT, LiveDemuxer, Pipe, STEP, Url, io_other, stopped, stopped_err};
use crate::{Error, Result};

#[derive(Clone, PartialEq, Eq)]
enum Mode {
    Caller,
    Listener,
    Rendezvous,
}

#[derive(Clone)]
struct Target {
    mode: Mode,
    host: String,
    port: u16,
    passphrase: Option<String>,
    key_size: u16,
    stream_id: Option<String>,
    latency: Option<Duration>,
}

impl Target {
    fn parse(location: &str) -> Result<Target> {
        let url = Url::parse(location)?;
        let port = url.port.ok_or_else(|| Error::Invalid("an SRT address needs a port".into()))?;
        let mode = match url.param("mode").as_deref().map(str::to_ascii_lowercase).as_deref() {
            Some("listener") | Some("server") => Mode::Listener,
            Some("rendezvous") => Mode::Rendezvous,
            Some("caller") | Some("client") => Mode::Caller,
            _ if url.host.is_empty() => Mode::Listener,
            _ => Mode::Caller,
        };
        let latency = url
            .param("latency")
            .and_then(|v| v.parse::<u64>().ok())
            .map(|v| if v < 1000 { Duration::from_millis(v) } else { Duration::from_micros(v) });
        let key_size = url
            .param("pbkeylen")
            .and_then(|v| v.parse::<u16>().ok())
            .filter(|k| matches!(k, 16 | 24 | 32))
            .unwrap_or(16);
        Ok(Target {
            mode,
            host: url.host.clone(),
            port,
            passphrase: url.param("passphrase").filter(|p| !p.is_empty()),
            key_size,
            stream_id: url.param("streamid").filter(|s| !s.is_empty()),
            latency,
        })
    }

    fn remote(&self) -> Result<SocketAddr> {
        let host = if self.host.is_empty() { "127.0.0.1" } else { self.host.as_str() };
        (host, self.port).to_socket_addrs()?.next().ok_or_else(|| io_other(format!("{host} wasn't found")))
    }
}

/// Opens an SRT input: a live demuxer that calls (or listens) again whenever the stream ends.
pub fn open(location: &str, stop: Arc<AtomicBool>) -> Result<LiveDemuxer> {
    let target = Target::parse(location)?;
    LiveDemuxer::open("SRT", Box::new(move |stop| connect(&target, stop)), stop)
}

/// One connection: its SRT socket on a thread of its own, the stream read from a pipe.
fn connect(target: &Target, stop: &Arc<AtomicBool>) -> Result<Box<dyn crate::Demuxer>> {
    let (tx, pipe) = Pipe::new(stop.clone());
    let (ready_tx, ready) = std::sync::mpsc::channel::<std::result::Result<(), String>>();
    let target = target.clone();
    let remote = if target.mode == Mode::Listener { None } else { Some(target.remote()?) };
    let stop2 = stop.clone();
    std::thread::Builder::new().name("lightair-srt-in".into()).spawn(move || {
        let rt = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
            Ok(rt) => rt,
            Err(e) => {
                let _ = ready_tx.send(Err(e.to_string()));
                return;
            }
        };
        rt.block_on(async move {
            // the largest payload, said in the handshake: the stack's default (1316) is taken by
            // other senders as the whole packet, leaving 1272 bytes for data, and every 1316-byte
            // message (seven TS packets, what senders send) was dropped by them
            let mut b = SrtSocket::builder().set(|o| o.sender.max_payload_size = srt_tokio::options::PacketSize(1456));
            if let Some(l) = target.latency {
                b = b.latency(l);
            }
            if let Some(p) = &target.passphrase {
                b = b.encryption(target.key_size, p.clone());
            }
            let connecting = async {
                match (&target.mode, remote) {
                    (Mode::Listener, _) => b.listen_on(target.port).await,
                    (Mode::Rendezvous, Some(r)) => b.local_port(target.port).rendezvous(r).await,
                    (_, Some(r)) => b.call(r, target.stream_id.as_deref()).await,
                    (_, None) => Err(std::io::Error::other("no address")),
                }
            };
            // a listener waits for its sender as long as it runs; a caller gives up after a while
            let wait_stop = async {
                let mut waited = Duration::ZERO;
                loop {
                    tokio::time::sleep(STEP).await;
                    waited += STEP;
                    if stopped(&stop2) || tx.closed() {
                        return "stopped".to_string();
                    }
                    if target.mode != Mode::Listener && waited > CONNECT {
                        return "the SRT server didn't answer".to_string();
                    }
                }
            };
            let mut socket = tokio::select! {
                r = connecting => match r {
                    Ok(s) => s,
                    Err(e) => {
                        let _ = ready_tx.send(Err(e.to_string()));
                        return;
                    }
                },
                why = wait_stop => {
                    let _ = ready_tx.send(Err(why));
                    return;
                }
            };
            let _ = ready_tx.send(Ok(()));
            tracing::debug!("SRT in: connected");
            loop {
                if stopped(&stop2) || tx.closed() {
                    break;
                }
                match tokio::time::timeout(STEP, socket.next()).await {
                    Err(_) => continue,
                    Ok(Some(Ok((_, data)))) => {
                        if !tx.send(data) {
                            break;
                        }
                    }
                    Ok(Some(Err(e))) => {
                        tracing::debug!("SRT in: {e}");
                        break;
                    }
                    Ok(None) => break,
                }
            }
            let _ = tokio::time::timeout(Duration::from_millis(500), socket.close_and_finish()).await;
        });
    })?;
    loop {
        match ready.recv_timeout(STEP) {
            Ok(Ok(())) => break,
            Ok(Err(e)) if stopped(stop) => {
                let _ = e;
                return Err(stopped_err());
            }
            Ok(Err(e)) => return Err(io_other(format!("SRT: {e}"))),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return Err(io_other("SRT: the connection failed")),
        }
    }
    live::ts_session(pipe)
}
