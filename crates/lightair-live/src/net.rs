//! HTTP and WebSocket plumbing the readers share: a browser-like client, and sockets that wake
//! up now and then so a reader can notice it's been stopped.

use std::net::TcpStream;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use tungstenite::stream::MaybeTlsStream;
use tungstenite::{Message, WebSocket};

/// What Lightair's requests say they are: the platforms' web pages answer browsers.
pub const USER_AGENT: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

/// The TLS every HTTP client here uses: rustls with ring, certificates checked by the system's
/// verifier.
pub fn tls_config() -> ureq::tls::TlsConfig {
    use ureq::tls::{RootCerts, TlsConfig, TlsProvider};
    TlsConfig::builder()
        .provider(TlsProvider::Rustls)
        // Android: the Mozilla roots (the system verifier wants a Java component there)
        .root_certs(if cfg!(target_os = "android") { RootCerts::WebPki } else { RootCerts::PlatformVerifier })
        .unversioned_rustls_crypto_provider(Arc::new(rustls::crypto::ring::default_provider()))
        .build()
}

/// The same TLS for WebSockets.
fn rustls_client() -> Result<Arc<rustls::ClientConfig>, String> {
    static CONFIG: OnceLock<Result<Arc<rustls::ClientConfig>, String>> = OnceLock::new();
    CONFIG
        .get_or_init(|| {
            let provider = Arc::new(rustls::crypto::ring::default_provider());
            #[cfg(target_os = "android")]
            {
                let roots = rustls::RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS.to_vec() };
                let config = rustls::ClientConfig::builder_with_provider(provider)
                    .with_safe_default_protocol_versions()
                    .map_err(|e| e.to_string())?
                    .with_root_certificates(roots)
                    .with_no_client_auth();
                return Ok(Arc::new(config));
            }
            #[allow(unreachable_code)]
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

pub fn agent() -> ureq::Agent {
    let config = ureq::Agent::config_builder()
        .tls_config(tls_config())
        .timeout_global(Some(Duration::from_secs(20)))
        .http_status_as_error(false)
        .build();
    with_dns(config)
}

/// An agent that looks names up as the app is set (the system, or encrypted DNS: a network
/// that blocks a platform by its name can't stop it).
pub fn with_dns(config: ureq::config::Config) -> ureq::Agent {
    ureq::Agent::with_parts(
        config,
        ureq::unversioned::transport::DefaultConnector::new(),
        lightair_dns::resolver(lightair_dns::Dns::Auto),
    )
}

/// GET as text; an error for anything but 2xx.
pub fn get(agent: &ureq::Agent, url: &str, headers: &[(&str, &str)]) -> Result<String, String> {
    let mut req = agent.get(url).header("User-Agent", USER_AGENT).header("Accept-Language", "en-US,en;q=0.9");
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    let mut res = req.call().map_err(|e| format!("{url}: {e}"))?;
    let status = res.status();
    let body = res.body_mut().read_to_string().map_err(|e| format!("{url}: {e}"))?;
    if !status.is_success() {
        return Err(format!("{url}: HTTP {}", status.as_u16()));
    }
    Ok(body)
}

pub fn get_json(agent: &ureq::Agent, url: &str, headers: &[(&str, &str)]) -> Result<serde_json::Value, String> {
    serde_json::from_str(&get(agent, url, headers)?).map_err(|e| format!("{url}: {e}"))
}

pub fn post_json(agent: &ureq::Agent, url: &str, body: &serde_json::Value) -> Result<serde_json::Value, String> {
    let mut res = agent
        .post(url)
        .header("User-Agent", USER_AGENT)
        .header("Content-Type", "application/json")
        .send(body.to_string())
        .map_err(|e| format!("{url}: {e}"))?;
    let status = res.status();
    let text = res.body_mut().read_to_string().map_err(|e| format!("{url}: {e}"))?;
    if !status.is_success() {
        return Err(format!("{url}: HTTP {}", status.as_u16()));
    }
    serde_json::from_str(&text).map_err(|e| format!("{url}: {e}"))
}

pub type Socket = WebSocket<MaybeTlsStream<TcpStream>>;

/// Opens a WebSocket whose reads give up after `tick`, so the caller can look at its stop flag.
pub fn connect(url: &str, tick: Duration) -> Result<Socket, String> {
    connect_with(url, &[], tick)
}

/// `connect`, with headers of its own (a subprotocol, an origin).
pub fn connect_with(url: &str, headers: &[(&'static str, &str)], tick: Duration) -> Result<Socket, String> {
    let mut request = tungstenite::client::IntoClientRequest::into_client_request(url).map_err(|e| e.to_string())?;
    request.headers_mut().insert("User-Agent", USER_AGENT.parse().unwrap());
    for (k, v) in headers {
        request.headers_mut().insert(*k, v.parse().map_err(|_| format!("bad header {k}"))?);
    }
    let uri = request.uri();
    let host =
        uri.host().ok_or_else(|| format!("{url}: no host"))?.trim_start_matches('[').trim_end_matches(']').to_string();
    let port = uri.port_u16().unwrap_or(if uri.scheme_str() == Some("wss") { 443 } else { 80 });
    let addrs = lightair_dns::lookup(&host, port, &lightair_dns::Dns::Auto).map_err(|e| format!("{url}: {e}"))?;
    let stream = TcpStream::connect(&addrs[..]).map_err(|e| format!("{url}: {e}"))?;
    let connector = tungstenite::Connector::Rustls(rustls_client()?);
    let (socket, _) = tungstenite::client_tls_with_config(request, stream, None, Some(connector))
        .map_err(|e| format!("{url}: {e}"))?;
    let tcp = match socket.get_ref() {
        MaybeTlsStream::Plain(s) => s,
        MaybeTlsStream::Rustls(s) => s.get_ref(),
        _ => return Err("unexpected stream".into()),
    };
    tcp.set_read_timeout(Some(tick)).map_err(|e| e.to_string())?;
    Ok(socket)
}

/// The next message, `None` when the read timed out (nothing yet).
pub fn read(socket: &mut Socket) -> Result<Option<Message>, String> {
    match socket.read() {
        Ok(m) => Ok(Some(m)),
        Err(tungstenite::Error::Io(e))
            if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) =>
        {
            Ok(None)
        }
        Err(e) => Err(e.to_string()),
    }
}

/// `{"a":{"b":…}}` → value at "a.b" (array indexes as numbers).
pub fn at<'a>(v: &'a serde_json::Value, path: &str) -> &'a serde_json::Value {
    path.split('.').fold(v, |v, k| match k.parse::<usize>() {
        Ok(i) => &v[i],
        Err(_) => &v[k],
    })
}

/// A JSON text object's text: `simpleText`, or its `runs` joined.
pub fn yt_text(v: &serde_json::Value) -> String {
    if let Some(s) = v["simpleText"].as_str() {
        return s.to_string();
    }
    v["runs"].as_array().map_or_else(String::new, |runs| runs.iter().filter_map(|r| r["text"].as_str()).collect())
}

/// The bytes at `url` (redirects followed; GitHub's release downloads), up to `limit` bytes.
pub fn download(url: &str, limit: u64) -> Result<Vec<u8>, String> {
    let agent = with_dns(
        ureq::Agent::config_builder()
            .tls_config(tls_config())
            .timeout_global(Some(Duration::from_secs(600)))
            .http_status_as_error(false)
            .build(),
    );
    let mut res = agent.get(url).header("User-Agent", USER_AGENT).call().map_err(|e| format!("{url}: {e}"))?;
    if !res.status().is_success() {
        return Err(format!("{url}: HTTP {}", res.status().as_u16()));
    }
    res.body_mut().with_config().limit(limit).read_to_vec().map_err(|e| format!("{url}: {e}"))
}
