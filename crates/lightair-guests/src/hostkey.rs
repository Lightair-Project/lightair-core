//! The Mac's own key for lightair.app (§2.1 of the guests protocol): one ECDSA P-256 key pair,
//! made here and never sent anywhere; lightair.app keeps its public half for each invite on
//! first use and checks every later host socket's signature against it, so no one else can be
//! the host's end of an invite.
//!
//! The private key is kept where the app says ([`set_secret_store`]: the Keychain), or else in a
//! file only this user can read (0600) in Lightair's data folder.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use ring::rand::SystemRandom;
use ring::signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, KeyPair};

use crate::{b64, unb64_vec};

/// The secret store's name for the key.
const NAME: &str = "guests-host-key";
const FILE: &str = "guests-host-key.p8";

type Get = Box<dyn Fn(&str) -> Option<String> + Send + Sync>;
type Set = Box<dyn Fn(&str, &str) + Send + Sync>;
static STORE: OnceLock<(Get, Set)> = OnceLock::new();

/// Where guests' secrets are kept (the app's Keychain), by name; the key (PKCS#8, base64url) is
/// the only one so far. Set once, before the first invite; without it the key is kept in a
/// file only this user can read.
pub fn set_secret_store(get: Get, set: Set) {
    let _ = STORE.set((get, set));
}

pub(crate) struct HostKey {
    pair: EcdsaKeyPair,
}

impl HostKey {
    /// The key kept for this Mac, made (and kept) if there's none.
    pub fn load_or_make(dir: Option<&Path>) -> Result<HostKey, String> {
        let rng = SystemRandom::new();
        let file = dir.map(|d| d.join(FILE));
        let kept: Option<Vec<u8>> = match STORE.get() {
            Some((get, _)) => get(NAME).and_then(|s| unb64_vec(&s)),
            None => file.as_ref().and_then(|f| std::fs::read(f).ok()),
        };
        if let Some(pkcs8) = kept
            && let Ok(pair) = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &pkcs8, &rng)
        {
            return Ok(HostKey { pair });
        }
        let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng).map_err(|e| e.to_string())?;
        match (STORE.get(), &file) {
            (Some((_, set)), _) => set(NAME, &b64(pkcs8.as_ref())),
            (None, Some(f)) => {
                if let Err(e) = write_private(f, pkcs8.as_ref()) {
                    tracing::warn!(%e, "guests: couldn't keep this computer's key for lightair.app");
                }
            }
            (None, None) => {}
        }
        let pair = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, pkcs8.as_ref(), &rng)
            .map_err(|e| e.to_string())?;
        Ok(HostKey { pair })
    }

    /// The public key as the protocol sends it: base64url of the uncompressed point (65 bytes).
    pub fn public(&self) -> String {
        b64(self.pair.public_key().as_ref())
    }

    /// Signs `message`: base64url of `r || s` (64 bytes, as Web Crypto verifies).
    pub fn sign(&self, message: &[u8]) -> Result<String, String> {
        let sig = self.pair.sign(&SystemRandom::new(), message).map_err(|e| e.to_string())?;
        Ok(b64(sig.as_ref()))
    }
}

fn write_private(path: &PathBuf, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d)?;
    }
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
