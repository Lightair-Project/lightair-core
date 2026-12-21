//! This Mac proving itself to lightair.app: the invite's id and the signed challenge, as
//! lightair-web's Worker checks them (`src/guests/checks.ts`: `inviteId`, `verifyHost`).

use std::path::PathBuf;

use ring::signature::{ECDSA_P256_SHA256_FIXED, UnparsedPublicKey};

use super::*;
use crate::hostkey::HostKey;

fn scratch(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("lightair-guests-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

#[test]
fn an_invites_id_is_the_hash_of_its_links_secret() {
    // the link's secret is base64url of the token; lightair.app names the invite by
    // base64url(SHA-256(secret)) (worked out independently for this token)
    let token: [u8; 24] = std::array::from_fn(|i| i as u8);
    assert_eq!(b64(&token), "AAECAwQFBgcICQoLDA0ODxAREhMUFRYX");
    assert_eq!(invite_id(&token), "v_yzzErpsb4YZGvkopAiMyhfCec-ZLiKghyU_t94hGI");
}

#[test]
fn the_challenge_is_signed_as_web_crypto_verifies_it() {
    // ECDSA P-256 with SHA-256 over "lightair-guests/1 host\n<H>\n<nonce>", the signature r‖s
    // (64 bytes), the key the uncompressed point (65 bytes)
    let dir = scratch("sign");
    let key = HostKey::load_or_make(Some(&dir)).unwrap();
    let h = invite_id(&[7; 24]);
    let nonce = "bm9uY2Utc2VudC1ieS10aGUtb2JqZWN0";
    let sig = crate::unb64_vec(&key.sign(challenge_text(&h, nonce).as_bytes()).unwrap()).unwrap();
    let public = crate::unb64_vec(&key.public()).unwrap();
    assert_eq!((sig.len(), public.len(), public[0]), (64, 65, 4));
    let message = format!("lightair-guests/1 host\n{h}\n{nonce}");
    let verifier = UnparsedPublicKey::new(&ECDSA_P256_SHA256_FIXED, &public);
    assert!(verifier.verify(message.as_bytes(), &sig).is_ok(), "the signature doesn't verify");
    assert!(verifier.verify(format!("lightair-guests/1 host\n{h}\nanother").as_bytes(), &sig).is_err());
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn the_macs_key_is_kept_and_the_same_next_time() {
    // lightair.app keeps an invite's key on first use: a new key would lock the Mac out of
    // its own reusable links
    let dir = scratch("kept");
    let first = HostKey::load_or_make(Some(&dir)).unwrap().public();
    let again = HostKey::load_or_make(Some(&dir)).unwrap().public();
    assert_eq!(first, again);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let file = std::fs::read_dir(&dir).unwrap().flatten().next().unwrap().path();
        let mode = std::fs::metadata(&file).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "{} can be read by others", file.display());
    }
    let _ = std::fs::remove_dir_all(dir);
}
