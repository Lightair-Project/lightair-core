//! The host's own storage for guests' recordings: an S3-compatible bucket (Cloudflare R2 for
//! now). The bucket's keys never leave this computer: each guest's page gets short-lived,
//! pre-signed upload addresses (AWS Signature Version 4 in the query, made here) for its own
//! slots only (`put-urls`), uploads each piece straight there, and keeps a manifest beside them.
//! This computer fetches what's there (the manifest, then each piece, its SHA-256 checked), writes
//! it into the recording's own folder like a piece that came over the call, tells the page, and
//! deletes it from the bucket.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime};

use ring::hmac;
use serde_json::{Value, json};

use crate::Inner;
use crate::fetch;

/// How long an upload address works.
const PUT_FOR: Duration = Duration::from_secs(6 * 3600);
/// Slots given at once: 32 (the protocol allows 64, but a control message is at most 16 KiB and
/// a pre-signed address about 400 bytes); the page asks for more with 16 left.
const SLOTS: u64 = 32;
/// How long a fetch address works (used at once).
const GET_FOR: u32 = 300;

/// The host's bucket.
#[derive(Clone, PartialEq, Eq)]
pub struct Storage {
    /// `https://<account>.r2.cloudflarestorage.com` (path-style: the bucket comes after it).
    pub endpoint: String,
    pub bucket: String,
    pub access_key_id: String,
    pub secret_access_key: String,
    /// `auto` for R2.
    pub region: String,
}

impl std::fmt::Debug for Storage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // never the secret
        f.debug_struct("Storage").field("endpoint", &self.endpoint).field("bucket", &self.bucket).finish()
    }
}

/// A character kept as it is in a signed URI (RFC 3986's unreserved).
fn unreserved(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~')
}

fn encode(s: &str, keep_slash: bool) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if unreserved(b) || (keep_slash && b == b'/') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> Vec<u8> {
    hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, key), data).as_ref().to_vec()
}

impl Storage {
    /// R2's address for an account.
    pub fn r2(account_id: &str, bucket: &str, access_key_id: &str, secret_access_key: &str) -> Storage {
        Storage {
            endpoint: format!("https://{account_id}.r2.cloudflarestorage.com"),
            bucket: bucket.into(),
            access_key_id: access_key_id.into(),
            secret_access_key: secret_access_key.into(),
            region: "auto".into(),
        }
    }

    /// The origin guests' pages upload to (for their Content Security Policy).
    pub fn origin(&self) -> Option<String> {
        let u = fetch::Url::parse(&self.endpoint).ok()?;
        Some(format!("{}://{}", if u.secure { "https" } else { "http" }, u.authority()))
    }

    /// A pre-signed address for `method` on `object`, working for `expires` seconds from `now`
    /// (AWS Signature Version 4, query parameters; the payload unsigned).
    pub fn presign(&self, method: &str, object: &str, expires: u32, now: SystemTime) -> Result<String, String> {
        let u = fetch::Url::parse(&self.endpoint)?;
        let t = time::OffsetDateTime::from_unix_timestamp(
            now.duration_since(SystemTime::UNIX_EPOCH).map_err(|e| e.to_string())?.as_secs() as i64,
        )
        .map_err(|e| e.to_string())?;
        let date = format!("{:04}{:02}{:02}", t.year(), u8::from(t.month()), t.day());
        let stamp = format!("{date}T{:02}{:02}{:02}Z", t.hour(), t.minute(), t.second());
        let scope = format!("{date}/{}/s3/aws4_request", self.region);
        let path = format!("/{}/{}", encode(&self.bucket, false), encode(object, true));
        let mut query = [
            ("X-Amz-Algorithm", "AWS4-HMAC-SHA256".to_string()),
            ("X-Amz-Credential", format!("{}/{scope}", self.access_key_id)),
            ("X-Amz-Date", stamp.clone()),
            ("X-Amz-Expires", expires.clamp(1, 604_800).to_string()),
            ("X-Amz-SignedHeaders", "host".to_string()),
        ]
        .iter()
        .map(|(k, v)| format!("{}={}", encode(k, false), encode(v, false)))
        .collect::<Vec<_>>();
        query.sort();
        let query = query.join("&");
        let canonical = format!("{method}\n{path}\n{query}\nhost:{}\n\nhost\nUNSIGNED-PAYLOAD", u.authority());
        let to_sign = format!(
            "AWS4-HMAC-SHA256\n{stamp}\n{scope}\n{}",
            hex(ring::digest::digest(&ring::digest::SHA256, canonical.as_bytes()).as_ref())
        );
        let k_date = hmac_sha256(format!("AWS4{}", self.secret_access_key).as_bytes(), date.as_bytes());
        let k_region = hmac_sha256(&k_date, self.region.as_bytes());
        let k_service = hmac_sha256(&k_region, b"s3");
        let k_signing = hmac_sha256(&k_service, b"aws4_request");
        let signature = hex(&hmac_sha256(&k_signing, to_sign.as_bytes()));
        Ok(format!("{}{path}?{query}&X-Amz-Signature={signature}", self.endpoint.trim_end_matches('/')))
    }
}

/// Where a guest's slot `n` for `rec` lives in the bucket.
fn slot_object(rec: &str, key: &str, n: u64) -> String {
    format!("guests/{rec}/{}/slot-{n:06}", safe(key))
}

fn manifest_object(rec: &str, key: &str) -> String {
    format!("guests/{rec}/{}/manifest.json", safe(key))
}

fn safe(key: &str) -> String {
    key.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_').take(64).collect()
}

/// The `put-urls` message for `key`'s guest: slots `from` to `from + 63` and the manifest.
pub(crate) fn put_urls(storage: &Storage, rec: &str, key: &str, from: u64) -> Result<Value, String> {
    let now = SystemTime::now();
    let urls: Result<Vec<String>, String> = (from..from + SLOTS)
        .map(|n| storage.presign("PUT", &slot_object(rec, key, n), PUT_FOR.as_secs() as u32, now))
        .collect();
    let manifest = storage.presign("PUT", &manifest_object(rec, key), PUT_FOR.as_secs() as u32, now)?;
    let expires = now.duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64) + PUT_FOR.as_millis() as u64;
    let mut urls = urls?;
    // fewer if they'd make a control message too large
    loop {
        let m = json!({"t": "put-urls", "rec": rec, "from": from, "urls": urls, "manifest": manifest, "expiresAt": expires});
        if m.to_string().len() <= crate::peer::CONTROL_MAX || urls.len() <= 1 {
            return Ok(m);
        }
        urls.truncate(urls.len() / 2);
    }
}

/// Sends `key`'s guest upload addresses for `rec` from slot `from` (on the control channel, and
/// through signalling so they arrive while the call is down).
pub(crate) fn send_urls(inner: &Inner, key: &str, rec: &str, from: u64) {
    let Some(storage) = inner.storage.lock().clone() else { return };
    match put_urls(&storage, rec, key, from) {
        Ok(m) => {
            inner.uploads.lock().in_storage.insert((key.to_string(), rec.to_string()));
            crate::channel::send(inner, key, &m);
            let state = inner.state.lock();
            if let Some(s) = state.invites.iter().find(|i| i.key == key).and_then(|i| i.guest.as_ref()?.proto.as_ref()) {
                s.send(m);
            }
        }
        Err(e) => tracing::warn!(%e, "guests: couldn't make upload addresses"),
    }
}

/// The page has fewer than 16 upload addresses left for `rec`.
pub(crate) fn more_urls(inner: &Arc<Inner>, key: &str, rec: &str, from: u64) {
    send_urls(inner, key, rec, from);
}

/// Fetches what guests uploaded to the bucket (on a thread of its own, one round at a time):
/// for each guest of each recording, the manifest, then each piece not here yet.
pub(crate) fn fetch_round(inner: &Arc<Inner>) {
    static RUNNING: AtomicBool = AtomicBool::new(false);
    let Some(storage) = inner.storage.lock().clone() else { return };
    let wanted = inner.storage_fetches();
    if wanted.is_empty() || RUNNING.swap(true, Ordering::Relaxed) {
        return;
    }
    let weak = Arc::downgrade(inner);
    let spawned = std::thread::Builder::new().name("lightair-guests-fetch".into()).spawn(move || {
        for (key, rec) in wanted {
            let Some(inner) = weak.upgrade() else { break };
            if let Err(e) = fetch_one(&inner, &storage, &key, &rec) {
                tracing::info!(%e, "guests: fetching a guest's recording from storage");
            }
        }
        RUNNING.store(false, Ordering::Relaxed);
    });
    if spawned.is_err() {
        RUNNING.store(false, Ordering::Relaxed);
    }
}

fn get(storage: &Storage, object: &str) -> Result<Option<Vec<u8>>, String> {
    let url = storage.presign("GET", object, GET_FOR, SystemTime::now())?;
    let r = fetch::request("GET", &url, &[], b"")?;
    match r.status {
        200 => Ok(Some(r.body)),
        404 => Ok(None),
        s => Err(format!("storage answered HTTP {s}")),
    }
}

fn delete(storage: &Storage, object: &str) {
    if let Ok(url) = storage.presign("DELETE", object, GET_FOR, SystemTime::now()) {
        let _ = fetch::request("DELETE", &url, &[], b"");
    }
}

fn fetch_one(inner: &Arc<Inner>, storage: &Storage, key: &str, rec: &str) -> Result<(), String> {
    let Some(text) = get(storage, &manifest_object(rec, key))? else { return Ok(()) };
    let m: Value = serde_json::from_slice(&text).map_err(|_| "a manifest that isn't JSON")?;
    if m["rec"] != rec {
        return Err("a manifest for another recording".into());
    }
    // its tracks, as the page announced them
    for t in m["tracks"].as_array().into_iter().flatten().take(16) {
        let mut t = t.clone();
        t["t"] = json!("rec-track");
        t["rec"] = json!(rec);
        crate::upload::on_storage_control(inner, key, &t);
    }
    let mut fetched = 0;
    for p in m["pieces"].as_array().into_iter().flatten().take(100_000) {
        let (Some(tag), Some(n), Some(slot)) = (p["tag"].as_u64(), p["n"].as_u64(), p["slot"].as_u64()) else { continue };
        if crate::upload::have(inner, key, rec, tag as u8, n as u32) {
            continue;
        }
        let Some(bytes) = get(storage, &slot_object(rec, key, slot))? else { continue };
        let mut announce = p.clone();
        announce["t"] = json!("piece");
        announce["rec"] = json!(rec);
        crate::upload::on_storage_control(inner, key, &announce);
        if crate::upload::put_whole(inner, key, rec, tag as u8, n as u32, &bytes) {
            delete(storage, &slot_object(rec, key, slot));
            fetched += 1;
        }
    }
    if m["done"] == true {
        crate::upload::storage_done(inner, key, rec);
    }
    if crate::upload::complete(inner, key, rec) {
        delete(storage, &manifest_object(rec, key));
        inner.uploads.lock().in_storage.remove(&(key.to_string(), rec.to_string()));
    }
    if fetched > 0 {
        tracing::info!(fetched, "guests: pieces fetched from storage");
    }
    Ok(())
}

#[cfg(test)]
#[path = "tests/storage.rs"]
mod tests;
