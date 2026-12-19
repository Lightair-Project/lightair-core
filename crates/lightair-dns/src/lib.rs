//! Finding a server's addresses: as the system does, or over encrypted DNS (DNS over HTTPS,
//! RFC 8484) at a provider whose addresses are written here. A network that blocks a platform
//! by its name (its DNS answering with a block page, as some internet providers do for Kick)
//! can't change that answer, and nothing here asks the system's DNS, not even to find the
//! provider (only a custom provider's own name, if it has one). Names only this computer or its
//! network knows (`localhost`, single labels, `.local`, `.lan`, `.home.arpa`, `.internal`, the
//! hosts file's) always go to the system's DNS ([`is_local_name`]).
//!
//! [`set_default`] is the app's choice; [`set_for_host`] a destination's own for its server
//! ([`Dns::Auto`]: the app's). [`lookup`] answers with every address found, IPv4 first; [`resolver`] gives HTTP
//! clients (ureq) the same.

use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, ToSocketAddrs};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

pub use lightair_model::Dns;
use parking_lot::Mutex;

/// How long a provider has to answer.
const ASK: Duration = Duration::from_secs(5);
/// Answers are kept at least this long, and at most this long, whatever their TTL says.
const KEEP_MIN: Duration = Duration::from_secs(30);
const KEEP_MAX: Duration = Duration::from_secs(3600);

static DEFAULT: Mutex<Dns> = Mutex::new(Dns::System);

/// The app's choice, for every lookup that doesn't name its own.
pub fn set_default(dns: Dns) {
    let dns = match dns {
        // a custom provider with no usable address yet: the system's, until it has one
        Dns::Custom(url) if !url.trim().starts_with("https://") => Dns::System,
        Dns::Auto => Dns::System,
        other => other,
    };
    let mut d = DEFAULT.lock();
    if *d != dns {
        *d = dns;
        *CACHE.lock() = None;
    }
}

/// The app's choice.
pub fn default() -> Dns {
    DEFAULT.lock().clone()
}

/// Choices made for one server's name (a destination's own), by host.
static FOR_HOST: Mutex<Option<HashMap<String, Dns>>> = Mutex::new(None);

/// Looks `host` up as `dns` says from now on, whoever asks ([`Dns::Auto`]: as the app is set
/// again). A destination's own choice, set before it connects: the senders look its server up
/// with [`Dns::Auto`].
pub fn set_for_host(host: &str, dns: Dns) {
    let host = host.trim().trim_start_matches('[').trim_end_matches(']').to_ascii_lowercase();
    let mut map = FOR_HOST.lock();
    let map = map.get_or_insert_with(HashMap::new);
    if dns.is_auto() {
        map.remove(&host);
    } else {
        map.insert(host, dns);
    }
}

/// `dns` as it applies to `host`: for [`Dns::Auto`], the choice made for that host, else the
/// app's.
pub fn effective_for(host: &str, dns: &Dns) -> Dns {
    if !dns.is_auto() {
        return dns.clone();
    }
    let own = FOR_HOST.lock().as_ref().and_then(|m| m.get(&host.to_ascii_lowercase()).cloned());
    own.unwrap_or_else(default)
}

/// `dns` as it applies: the app's for [`Dns::Auto`].
pub fn effective(dns: &Dns) -> Dns {
    if dns.is_auto() { default() } else { dns.clone() }
}

/// Every address of `host` (a name or an IP address) at `port`, looked up as `dns` says: IPv4
/// first. An error says the name wasn't found, or why the provider couldn't be asked.
pub fn lookup(host: &str, port: u16, dns: &Dns) -> io::Result<Vec<SocketAddr>> {
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    if let Ok(ip) = bare.parse::<IpAddr>() {
        return Ok(vec![SocketAddr::new(ip, port)]);
    }
    let dns = if is_local_name(bare) { Dns::System } else { effective_for(bare, dns) };
    let ips = match &dns {
        Dns::Auto | Dns::System => {
            // IPv4 first, as for a provider's answer (`localhost` is `::1` first on a Mac, and
            // the senders take the first address)
            return (host, port).to_socket_addrs().map(|a| {
                let mut all: Vec<SocketAddr> = a.collect();
                all.sort_by_key(|a| a.is_ipv6());
                all
            });
        }
        _ => ask_cached(&dns, host)?,
    };
    if ips.is_empty() {
        return Err(io::Error::new(io::ErrorKind::NotFound, format!("{host} wasn't found ({})", dns.label())));
    }
    Ok(ips.into_iter().map(|ip| SocketAddr::new(ip, port)).collect())
}

/// Names that only this computer or its own network can answer: `localhost` and `*.localhost`,
/// a name of one label, `.local` (mDNS), `.lan`, `.home.arpa`, `.internal`, and any name in the
/// hosts file. They go to the system's DNS whatever is chosen: a public provider can't know
/// them.
pub fn is_local_name(host: &str) -> bool {
    let h = host.trim().trim_start_matches('[').trim_end_matches(']').trim_end_matches('.').to_ascii_lowercase();
    if h.is_empty() || h.parse::<IpAddr>().is_ok() || !h.contains('.') {
        return true;
    }
    const SUFFIXES: [&str; 5] = ["localhost", "local", "lan", "home.arpa", "internal"];
    if SUFFIXES.iter().any(|s| h == *s || h.ends_with(&format!(".{s}"))) {
        return true;
    }
    in_hosts_file(&h)
}

/// Whether the hosts file names `host` (lower case).
fn in_hosts_file(host: &str) -> bool {
    #[cfg(windows)]
    let path = std::path::PathBuf::from(std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into()))
        .join("System32\\drivers\\etc\\hosts");
    #[cfg(not(windows))]
    let path = std::path::PathBuf::from("/etc/hosts");
    let Ok(text) = std::fs::read_to_string(path) else { return false };
    hosts_names(&text).any(|n| n == host)
}

/// The names a hosts file's lines give (after the address; `#` starts a comment).
fn hosts_names(text: &str) -> impl Iterator<Item = String> + '_ {
    text.lines().flat_map(|l| {
        let l = l.split('#').next().unwrap_or("");
        l.split_whitespace().skip(1).map(|n| n.to_ascii_lowercase()).collect::<Vec<_>>()
    })
}

/// A name's answer, kept until it runs out.
struct Kept {
    ips: Vec<IpAddr>,
    until: Instant,
}

static CACHE: Mutex<Option<HashMap<(Dns, String), Kept>>> = Mutex::new(None);

fn ask_cached(dns: &Dns, host: &str) -> io::Result<Vec<IpAddr>> {
    let key = (dns.clone(), host.to_ascii_lowercase());
    if let Some(k) = CACHE.lock().get_or_insert_with(HashMap::new).get(&key)
        && k.until > Instant::now()
    {
        return Ok(k.ips.clone());
    }
    let mut ips = Vec::new();
    let mut ttl = KEEP_MAX;
    let mut last = None;
    // A (IPv4) then AAAA (IPv6): IPv4 first, as most ingest servers are reached best that way
    for kind in [KIND_A, KIND_AAAA] {
        match ask(dns, &key.1, kind) {
            Ok((found, t)) => {
                ttl = ttl.min(t);
                ips.extend(found);
            }
            Err(e) => last = Some(e),
        }
    }
    if ips.is_empty()
        && let Some(e) = last
    {
        return Err(e);
    }
    let keep = ttl.clamp(KEEP_MIN, KEEP_MAX);
    CACHE.lock().get_or_insert_with(HashMap::new).insert(key, Kept { ips: ips.clone(), until: Instant::now() + keep });
    Ok(ips)
}

/// A built-in provider: its DNS-over-HTTPS address and the IP addresses its name has, so it's
/// reached without asking any DNS while its certificate is still checked by that name.
fn provider(dns: &Dns) -> Option<(&'static str, &'static [&'static str])> {
    Some(match dns {
        Dns::Cloudflare => ("cloudflare-dns.com", &["1.1.1.1", "1.0.0.1", "2606:4700:4700::1111"]),
        Dns::Google => ("dns.google", &["8.8.8.8", "8.8.4.4", "2001:4860:4860::8888"]),
        Dns::Quad9 => ("dns.quad9.net", &["9.9.9.9", "149.112.112.112", "2620:fe::fe"]),
        Dns::Mullvad => ("dns.mullvad.net", &["194.242.2.2", "2a07:e340::2"]),
        _ => return None,
    })
}

/// Where `dns` takes DNS-over-HTTPS queries.
fn endpoint(dns: &Dns) -> Option<String> {
    match dns {
        Dns::Custom(url) => Some(url.trim().to_string()).filter(|u| u.starts_with("https://")),
        other => provider(other).map(|(host, _)| format!("https://{host}/dns-query")),
    }
}

const KIND_A: u16 = 1;
const KIND_AAAA: u16 = 28;

/// Asks `dns` for `host`'s addresses of one kind: them and how long they hold.
fn ask(dns: &Dns, host: &str, kind: u16) -> io::Result<(Vec<IpAddr>, Duration)> {
    let query = encode_query(host, kind)?;
    let answer = match (dns, provider(dns)) {
        // Quad9's and Mullvad's DNS over HTTPS wants HTTP/2: their DNS over TLS instead
        (Dns::Quad9 | Dns::Mullvad, Some((name, ips))) => over_tls(name, ips, &query),
        _ => {
            let url = endpoint(dns).ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "a custom DNS address starts with https://".to_string())
            })?;
            post(&url, &query)
        }
    }
    .map_err(|e| io::Error::other(format!("{} didn't answer: {e}", dns.label())))?;
    decode_answer(&answer, kind)
}

/// The HTTPS client that asks the providers: a built-in provider's name is its addresses
/// written here ([`Pinned`]); the system's DNS finds a custom provider's own name only.
fn agent() -> &'static ureq::Agent {
    static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
    AGENT.get_or_init(|| {
        use ureq::tls::{RootCerts, TlsConfig, TlsProvider};
        let tls = TlsConfig::builder()
            .provider(TlsProvider::Rustls)
            .root_certs(RootCerts::WebPki)
            .unversioned_rustls_crypto_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .build();
        let config =
            ureq::Agent::config_builder().tls_config(tls).timeout_global(Some(ASK)).http_status_as_error(false).build();
        ureq::Agent::with_parts(config, ureq::unversioned::transport::DefaultConnector::new(), Pinned)
    })
}

fn post(url: &str, query: &[u8]) -> Result<Vec<u8>, String> {
    let mut res = agent()
        .post(url)
        .header("Content-Type", "application/dns-message")
        .header("Accept", "application/dns-message")
        .send(query)
        .map_err(|e| e.to_string())?;
    if !res.status().is_success() {
        return Err(format!("HTTP {}", res.status().as_u16()));
    }
    res.body_mut().with_config().limit(64 * 1024).read_to_vec().map_err(|e| e.to_string())
}

/// Asks over DNS over TLS (RFC 7858: the query and its answer, each after its length, on a TLS
/// connection to port 853), at the first of `ips` that takes the connection.
fn over_tls(name: &'static str, ips: &[&str], query: &[u8]) -> Result<Vec<u8>, String> {
    use std::io::{Read, Write};
    static CONFIG: OnceLock<Arc<rustls::ClientConfig>> = OnceLock::new();
    let config = CONFIG
        .get_or_init(|| {
            let roots = rustls::RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS.to_vec() };
            let provider = Arc::new(rustls::crypto::ring::default_provider());
            Arc::new(
                rustls::ClientConfig::builder_with_provider(provider)
                    .with_safe_default_protocol_versions()
                    .expect("TLS 1.2 and 1.3 are supported")
                    .with_root_certificates(roots)
                    .with_no_client_auth(),
            )
        })
        .clone();
    let mut last = format!("{name} took no connection");
    for ip in ips.iter().filter_map(|ip| ip.parse::<IpAddr>().ok()) {
        let tcp = match std::net::TcpStream::connect_timeout(&SocketAddr::new(ip, 853), ASK) {
            Ok(t) => t,
            Err(e) => {
                last = e.to_string();
                continue;
            }
        };
        let _ = tcp.set_read_timeout(Some(ASK));
        let _ = tcp.set_write_timeout(Some(ASK));
        let server = rustls::pki_types::ServerName::try_from(name).map_err(|e| e.to_string())?;
        let conn = rustls::ClientConnection::new(config.clone(), server).map_err(|e| e.to_string())?;
        let mut tls = rustls::StreamOwned::new(conn, tcp);
        let mut msg = (query.len() as u16).to_be_bytes().to_vec();
        msg.extend_from_slice(query);
        tls.write_all(&msg).map_err(|e| e.to_string())?;
        let mut len = [0u8; 2];
        tls.read_exact(&mut len).map_err(|e| e.to_string())?;
        let mut answer = vec![0u8; u16::from_be_bytes(len) as usize];
        tls.read_exact(&mut answer).map_err(|e| e.to_string())?;
        return Ok(answer);
    }
    Err(last)
}

/// A DNS query for `host`'s records of `kind` (RFC 1035 §4; id 0, as RFC 8484 asks, so answers
/// cache well).
fn encode_query(host: &str, kind: u16) -> io::Result<Vec<u8>> {
    let mut q = vec![0, 0, 0x01, 0x00, 0, 1, 0, 0, 0, 0, 0, 0];
    for label in host.trim_end_matches('.').split('.') {
        if label.is_empty() || label.len() > 63 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, format!("{host} isn't a server name")));
        }
        q.push(label.len() as u8);
        q.extend_from_slice(label.as_bytes());
    }
    q.push(0);
    q.extend_from_slice(&kind.to_be_bytes());
    q.extend_from_slice(&1u16.to_be_bytes());
    Ok(q)
}

/// The addresses of `kind` in a DNS answer, and the shortest TTL among them.
fn decode_answer(m: &[u8], kind: u16) -> io::Result<(Vec<IpAddr>, Duration)> {
    let bad = || io::Error::new(io::ErrorKind::InvalidData, "a DNS answer that can't be read");
    if m.len() < 12 {
        return Err(bad());
    }
    let u16_at = |i: usize| m.get(i..i + 2).map(|b| u16::from_be_bytes([b[0], b[1]])).ok_or_else(bad);
    let rcode = m[3] & 0x0f;
    // 3: no such name; an empty answer, not an error, so the other kind still counts
    if rcode == 3 {
        return Ok((Vec::new(), KEEP_MIN));
    }
    if rcode != 0 {
        return Err(io::Error::other(format!("the DNS answer was an error (code {rcode})")));
    }
    let (questions, answers) = (u16_at(4)?, u16_at(6)?);
    let mut i = 12;
    for _ in 0..questions {
        i = skip_name(m, i).ok_or_else(bad)? + 4;
    }
    let mut ips = Vec::new();
    let mut ttl = u32::MAX;
    for _ in 0..answers {
        i = skip_name(m, i).ok_or_else(bad)?;
        let (rtype, len) = (u16_at(i)?, u16_at(i + 8)? as usize);
        let t = m.get(i + 4..i + 8).map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]])).ok_or_else(bad)?;
        let data = m.get(i + 10..i + 10 + len).ok_or_else(bad)?;
        match (rtype, len) {
            (KIND_A, 4) if kind == KIND_A => {
                ips.push(IpAddr::V4(Ipv4Addr::new(data[0], data[1], data[2], data[3])));
                ttl = ttl.min(t);
            }
            (KIND_AAAA, 16) if kind == KIND_AAAA => {
                let mut b = [0u8; 16];
                b.copy_from_slice(data);
                ips.push(IpAddr::V6(Ipv6Addr::from(b)));
                ttl = ttl.min(t);
            }
            // CNAMEs and the rest: the addresses they lead to follow in the same answer
            _ => {}
        }
        i += 10 + len;
    }
    let ttl = if ttl == u32::MAX { KEEP_MIN } else { Duration::from_secs(ttl as u64) };
    Ok((ips, ttl))
}

/// Where the name starting at `i` ends (labels, or a pointer to an earlier name).
fn skip_name(m: &[u8], mut i: usize) -> Option<usize> {
    loop {
        let len = *m.get(i)?;
        match len {
            0 => return Some(i + 1),
            l if l & 0xc0 == 0xc0 => return Some(i + 2),
            l => i += 1 + l as usize,
        }
    }
}

/// The providers' own names, answered from the addresses written here (others: the system's).
#[derive(Debug)]
struct Pinned;

impl ureq::unversioned::resolver::Resolver for Pinned {
    fn resolve(
        &self,
        uri: &ureq::http::Uri,
        config: &ureq::config::Config,
        timeout: ureq::unversioned::transport::NextTimeout,
    ) -> Result<ureq::unversioned::resolver::ResolvedSocketAddrs, ureq::Error> {
        let host = uri.host().unwrap_or("");
        let pinned = [Dns::Cloudflare, Dns::Google, Dns::Quad9, Dns::Mullvad]
            .iter()
            .filter_map(provider)
            .find(|(name, _)| name.eq_ignore_ascii_case(host));
        let Some((_, ips)) = pinned else {
            return ureq::unversioned::resolver::DefaultResolver::default().resolve(uri, config, timeout);
        };
        let port = uri.port_u16().unwrap_or(443);
        let mut out = self.empty();
        for ip in ips.iter().filter_map(|ip| ip.parse::<IpAddr>().ok()) {
            let _ = out.try_push(SocketAddr::new(ip, port));
        }
        Ok(out)
    }
}

/// A resolver for ureq that looks names up as `dns` says (Auto: the app's choice at the time).
pub fn resolver(dns: Dns) -> Resolver {
    Resolver { dns }
}

/// [`resolver`]'s.
#[derive(Debug, Clone)]
pub struct Resolver {
    dns: Dns,
}

impl ureq::unversioned::resolver::Resolver for Resolver {
    fn resolve(
        &self,
        uri: &ureq::http::Uri,
        config: &ureq::config::Config,
        timeout: ureq::unversioned::transport::NextTimeout,
    ) -> Result<ureq::unversioned::resolver::ResolvedSocketAddrs, ureq::Error> {
        let host = uri.host().ok_or(ureq::Error::HostNotFound)?;
        let effective = effective_for(host, &self.dns);
        if matches!(effective, Dns::System) || is_local_name(host) {
            return ureq::unversioned::resolver::DefaultResolver::default().resolve(uri, config, timeout);
        }
        let port = uri.port_u16().unwrap_or(if uri.scheme_str() == Some("http") { 80 } else { 443 });
        let found = lookup(host, port, &effective).map_err(|e| {
            tracing::warn!(%host, %e, "encrypted DNS");
            ureq::Error::HostNotFound
        })?;
        let mut out = self.empty();
        for a in found {
            if out.try_push(a).is_err() {
                break;
            }
        }
        if out.is_empty() {
            return Err(ureq::Error::HostNotFound);
        }
        Ok(out)
    }
}
