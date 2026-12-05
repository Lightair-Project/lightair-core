//! The network inputs, against servers and senders run inside the tests on the loopback
//! (127.0.0.1, ports the system picks): what the live inputs read from a socket comes out as the
//! packets the same bytes give from a file, and a source that goes away and comes back is one
//! timeline. Nothing here reaches beyond this computer.

mod hls;
mod http;
mod kit;
mod reconnect;
pub mod rtmp;
mod rtsp;
pub mod srt;
pub mod udp;
