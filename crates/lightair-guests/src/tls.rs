//! The joining page's HTTPS identity: a self-signed ECDSA P-256 certificate for this computer's
//! addresses, kept in a folder of the app's so a guest's browser sees the same one each time
//! (browsers ask the guest once to go on to a page whose certificate no authority signed; the
//! camera needs HTTPS anywhere but on the guest's own computer).

use std::net::IpAddr;
use std::path::Path;
use std::sync::Arc;

const CERT: &str = "guests-cert.der";
const KEY: &str = "guests-key.der";

pub(crate) struct Identity {
    cert: Vec<u8>,
    key: Vec<u8>,
}

impl Identity {
    /// The identity kept in `dir` (made, and kept there, if there is none or it can't be read);
    /// `None` keeps nothing (a new one each start).
    pub fn load_or_make(dir: Option<&Path>, addresses: &[IpAddr]) -> Result<Identity, String> {
        if let Some(dir) = dir
            && let (Ok(cert), Ok(key)) = (std::fs::read(dir.join(CERT)), std::fs::read(dir.join(KEY)))
            && !cert.is_empty()
            && !key.is_empty()
        {
            return Ok(Identity { cert, key });
        }
        let made = Identity::make(addresses)?;
        if let Some(dir) = dir {
            let _ = std::fs::create_dir_all(dir);
            let wrote =
                std::fs::write(dir.join(CERT), &made.cert).and_then(|_| write_private(&dir.join(KEY), &made.key));
            if let Err(e) = wrote {
                tracing::warn!(%e, "guests: couldn't keep the page's certificate");
            }
        }
        Ok(made)
    }

    fn make(addresses: &[IpAddr]) -> Result<Identity, String> {
        let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).map_err(|e| e.to_string())?;
        let mut names = vec!["localhost".to_string()];
        names.extend(addresses.iter().map(|a| a.to_string()));
        let mut params = rcgen::CertificateParams::new(names).map_err(|e| e.to_string())?;
        params.distinguished_name.push(rcgen::DnType::CommonName, "Lightair guest link");
        let now = time::OffsetDateTime::now_utc();
        params.not_before = now - time::Duration::days(1);
        // browsers refuse server certificates valid longer than about 13 months
        params.not_after = now + time::Duration::days(390);
        let cert = params.self_signed(&key).map_err(|e| e.to_string())?;
        Ok(Identity { cert: cert.der().to_vec(), key: key.serialize_der() })
    }

    /// The server side of TLS 1.2 and 1.3 with this identity.
    pub fn server_config(&self) -> Result<Arc<rustls::ServerConfig>, String> {
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let key = rustls::pki_types::PrivateKeyDer::Pkcs8(self.key.clone().into());
        let cert = rustls::pki_types::CertificateDer::from(self.cert.clone());
        let mut config = rustls::ServerConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13, &rustls::version::TLS12])
            .map_err(|e| e.to_string())?
            .with_no_client_auth()
            .with_single_cert(vec![cert], key)
            .map_err(|e| e.to_string())?;
        config.alpn_protocols = vec![b"http/1.1".to_vec()];
        Ok(Arc::new(config))
    }
}

/// The key, readable by this user alone where the system has such permissions.
fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(path)?;
        f.write_all(bytes)
    }
    #[cfg(not(unix))]
    std::fs::write(path, bytes)
}
