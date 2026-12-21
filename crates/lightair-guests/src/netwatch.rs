//! Which network this computer is on, and noticing when that changes: its IPv4 and IPv6
//! addresses toward the internet and its default gateway (the router NAT-PMP and PCP talk to).
//!
//! On macOS a routing socket tells of every address and interface change as it happens, so
//! nothing is polled; elsewhere the network is looked at every [`POLL`] (a few system calls,
//! nothing sent).

use std::net::{Ipv4Addr, Ipv6Addr};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// How often the network is looked at where the system doesn't say when it changes.
#[cfg_attr(target_os = "macos", allow(dead_code))]
const POLL: Duration = Duration::from_secs(10);
/// How long a burst of changes (an interface coming up brings several) settles first.
const SETTLE: Duration = Duration::from_millis(1500);

/// The network as far as guests' calls care.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct Where {
    pub v4: Option<Ipv4Addr>,
    pub v6: Option<Ipv6Addr>,
    pub gateway: Option<Ipv4Addr>,
}

pub(crate) fn now() -> Where {
    Where { v4: crate::net::ipv4_address(), v6: crate::net::ipv6_address(), gateway: gateway_v4() }
}

/// The default IPv4 gateway (the router), if there is one.
pub(crate) fn gateway_v4() -> Option<Ipv4Addr> {
    #[cfg(target_os = "macos")]
    {
        macos::gateway()
    }
    #[cfg(target_os = "linux")]
    {
        // /proc/net/route: the default route's gateway, little-endian hex
        let text = std::fs::read_to_string("/proc/net/route").ok()?;
        text.lines().skip(1).find_map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            (f.len() > 2 && f[1] == "00000000")
                .then(|| u32::from_str_radix(f[2], 16).ok())
                .flatten()
                .map(|g| Ipv4Addr::from(g.swap_bytes()))
                .filter(|g| !g.is_unspecified())
        })
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        // no routing table read here yet: the usual home router's address, the first of this
        // computer's /24 (NAT-PMP and PCP get no answer if it's wrong, and nothing is mapped)
        let o = crate::net::ipv4_address()?.octets();
        crate::net::is_private_v4(Ipv4Addr::from(o)).then(|| Ipv4Addr::new(o[0], o[1], o[2], 1))
    }
}

/// Calls `changed` (on a thread of its own) whenever the network changes, until `stop` is set.
pub(crate) fn watch(stop: Arc<AtomicBool>, changed: impl Fn(Where) + Send + 'static) {
    let spawned = std::thread::Builder::new().name("lightair-guests-network".into()).spawn(move || {
        let mut last = now();
        #[cfg(target_os = "macos")]
        let mut events = macos::Events::open();
        while !stop.load(Ordering::Relaxed) {
            #[cfg(target_os = "macos")]
            let woke = match events.as_mut() {
                Some(e) => e.wait(Duration::from_secs(5)),
                None => {
                    std::thread::sleep(Duration::from_secs(10));
                    true
                }
            };
            #[cfg(not(target_os = "macos"))]
            let woke = {
                std::thread::sleep(POLL);
                true
            };
            if !woke || stop.load(Ordering::Relaxed) {
                continue;
            }
            // let a burst of changes settle before looking
            #[cfg(target_os = "macos")]
            if let Some(e) = events.as_mut() {
                let until = std::time::Instant::now() + SETTLE;
                while std::time::Instant::now() < until {
                    e.wait(until.saturating_duration_since(std::time::Instant::now()));
                }
            }
            #[cfg(not(target_os = "macos"))]
            let _ = SETTLE;
            let here = now();
            if here != last {
                tracing::info!(?here, "guests: the network changed");
                last = here;
                changed(here);
            }
        }
    });
    if spawned.is_err() {
        tracing::warn!("guests: couldn't watch the network");
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use std::net::Ipv4Addr;
    use std::time::Duration;

    /// A routing socket's file descriptor, closed when dropped.
    struct Fd(i32);

    impl Drop for Fd {
        fn drop(&mut self) {
            // SAFETY: a descriptor this owns, closed once
            unsafe { libc::close(self.0) };
        }
    }

    fn route_socket() -> Option<Fd> {
        // SAFETY: a plain socket call
        let fd = unsafe { libc::socket(libc::PF_ROUTE, libc::SOCK_RAW, libc::AF_UNSPEC) };
        (fd >= 0).then_some(Fd(fd))
    }

    fn set_timeout(fd: &Fd, d: Duration) {
        let tv = libc::timeval { tv_sec: d.as_secs() as libc::time_t, tv_usec: d.subsec_micros() as libc::suseconds_t };
        // SAFETY: `tv` is a valid timeval for the call's length
        unsafe {
            libc::setsockopt(
                fd.0,
                libc::SOL_SOCKET,
                libc::SO_RCVTIMEO,
                (&tv as *const libc::timeval).cast(),
                std::mem::size_of::<libc::timeval>() as libc::socklen_t,
            )
        };
    }

    /// The routing socket's messages about addresses, interfaces and routes.
    pub(super) struct Events {
        fd: Fd,
        buf: Vec<u8>,
    }

    impl Events {
        pub fn open() -> Option<Events> {
            Some(Events { fd: route_socket()?, buf: vec![0; 2048] })
        }

        /// Waits at most `d` for a change; whether one came.
        pub fn wait(&mut self, d: Duration) -> bool {
            set_timeout(&self.fd, d.max(Duration::from_millis(10)));
            // SAFETY: `buf` is writable for its length
            let n = unsafe { libc::read(self.fd.0, self.buf.as_mut_ptr().cast(), self.buf.len()) };
            if n < 4 {
                return false;
            }
            let kind = self.buf[3] as i32;
            // addresses and interfaces, not the routes the system adds and drops all the time
            // (neighbours' entries)
            matches!(kind, libc::RTM_NEWADDR | libc::RTM_DELADDR | libc::RTM_IFINFO)
        }
    }

    /// The default route's gateway, asked of the routing table (RTM_GET for 0.0.0.0/0).
    pub(super) fn gateway() -> Option<Ipv4Addr> {
        let fd = route_socket()?;
        set_timeout(&fd, Duration::from_secs(1));
        let header = std::mem::size_of::<libc::rt_msghdr>();
        let sin = std::mem::size_of::<libc::sockaddr_in>();
        let mut msg = vec![0u8; header + 2 * sin];
        // SAFETY: an all-zero header is valid; the fields are set below
        let mut h: libc::rt_msghdr = unsafe { std::mem::zeroed() };
        h.rtm_msglen = msg.len() as u16;
        h.rtm_version = libc::RTM_VERSION as u8;
        h.rtm_type = libc::RTM_GET as u8;
        h.rtm_flags = libc::RTF_UP | libc::RTF_GATEWAY;
        h.rtm_addrs = libc::RTA_DST | libc::RTA_NETMASK;
        // SAFETY: a process id
        h.rtm_pid = unsafe { libc::getpid() };
        h.rtm_seq = 1;
        // SAFETY: `msg` has room for the header; copied as bytes
        unsafe { std::ptr::copy_nonoverlapping((&h as *const libc::rt_msghdr).cast::<u8>(), msg.as_mut_ptr(), header) };
        for i in 0..2 {
            // destination and netmask: 0.0.0.0 each (the default route)
            let at = header + i * sin;
            msg[at] = sin as u8;
            msg[at + 1] = libc::AF_INET as u8;
        }
        // SAFETY: `msg` is readable for its length
        let wrote = unsafe { libc::write(fd.0, msg.as_ptr().cast(), msg.len()) };
        if wrote < 0 {
            return None;
        }
        let mut buf = vec![0u8; 1024];
        let pid = h.rtm_pid;
        for _ in 0..8 {
            // SAFETY: `buf` is writable for its length
            let n = unsafe { libc::read(fd.0, buf.as_mut_ptr().cast(), buf.len()) };
            if n < header as isize {
                return None;
            }
            // SAFETY: at least a header's bytes were read; read unaligned
            let r: libc::rt_msghdr = unsafe { std::ptr::read_unaligned(buf.as_ptr().cast()) };
            if r.rtm_pid != pid || r.rtm_seq != 1 || r.rtm_type != libc::RTM_GET as u8 {
                continue;
            }
            if r.rtm_errno != 0 || r.rtm_addrs & libc::RTA_GATEWAY == 0 {
                return None;
            }
            // the addresses follow in the order of their bits, each rounded up to 4 bytes
            let mut at = header;
            for bit in 0..8 {
                if r.rtm_addrs & (1 << bit) == 0 {
                    continue;
                }
                let len = *buf.get(at)? as usize;
                if (1 << bit) == libc::RTA_GATEWAY {
                    let family = *buf.get(at + 1)? as i32;
                    if family != libc::AF_INET || len < 8 {
                        return None;
                    }
                    let ip = Ipv4Addr::new(buf[at + 4], buf[at + 5], buf[at + 6], buf[at + 7]);
                    return (!ip.is_unspecified()).then_some(ip);
                }
                at += if len == 0 { 4 } else { len.div_ceil(4) * 4 };
            }
            return None;
        }
        None
    }
}
