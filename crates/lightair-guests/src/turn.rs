//! The host's relay: temporary TURN logins made on this computer for each call, through
//! Cloudflare Realtime TURN's key API (`POST …/turn/keys/<key id>/credentials/generate-ice-servers`
//! with the key's API token). The token never leaves this computer; only logins that expire
//! within [`LOGIN_TTL`] go to a guest.

use std::time::Duration;

use serde_json::{Value, json};

use crate::peer::IceServer;

/// How long a call's TURN login lasts (the protocol allows at most 12 hours).
pub const LOGIN_TTL: Duration = Duration::from_secs(12 * 3600);
/// Cloudflare Realtime's API.
pub const CLOUDFLARE_API: &str = "https://rtc.live.cloudflare.com/v1";

/// A TURN key at Cloudflare Realtime: its id and API token (kept in the Keychain by the app).
#[derive(Clone, PartialEq, Eq)]
pub struct Relay {
    pub key_id: String,
    pub api_token: String,
    /// The API's address ([`CLOUDFLARE_API`]; a stand-in on this computer for testing).
    pub endpoint: String,
}

impl std::fmt::Debug for Relay {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // never the token
        f.debug_struct("Relay").field("key_id", &self.key_id).field("endpoint", &self.endpoint).finish()
    }
}

impl Relay {
    pub fn cloudflare(key_id: &str, api_token: &str) -> Relay {
        Relay { key_id: key_id.into(), api_token: api_token.into(), endpoint: CLOUDFLARE_API.into() }
    }

    /// Logins for one call, valid for [`LOGIN_TTL`].
    pub fn logins(&self) -> Result<Vec<IceServer>, String> {
        if self.key_id.is_empty() || !self.key_id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') {
            return Err("The relay's key id isn't one.".into());
        }
        let url = format!(
            "{}/turn/keys/{}/credentials/generate-ice-servers",
            self.endpoint.trim_end_matches('/'),
            self.key_id
        );
        let auth = format!("Bearer {}", self.api_token);
        let body = json!({"ttl": LOGIN_TTL.as_secs()}).to_string();
        let r = crate::fetch::request(
            "POST",
            &url,
            &[("Authorization", &auth), ("Content-Type", "application/json")],
            body.as_bytes(),
        )?;
        if !(200..300).contains(&r.status) {
            return Err(format!("The relay refused (HTTP {}).", r.status));
        }
        let v: Value = serde_json::from_slice(&r.body).map_err(|_| "The relay's answer wasn't readable.")?;
        let servers = parse(&v);
        if servers.is_empty() { Err("The relay gave no servers.".into()) } else { Ok(servers) }
    }
}

/// The servers in the API's answer (`iceServers` as one object or a list), checked: `stun:`,
/// `turn:` or `turns:` URLs only, port 53 left out (browsers refuse it), at most 4 URLs a server
/// and 4 servers.
fn parse(v: &Value) -> Vec<IceServer> {
    let list: Vec<&Value> = match &v["iceServers"] {
        Value::Array(a) => a.iter().collect(),
        o @ Value::Object(_) => vec![o],
        _ => Vec::new(),
    };
    let mut out = Vec::new();
    for s in list.into_iter().take(4) {
        let urls: Vec<String> = match &s["urls"] {
            Value::String(u) => vec![u.clone()],
            Value::Array(a) => a.iter().filter_map(|u| u.as_str().map(str::to_string)).collect(),
            _ => Vec::new(),
        };
        let urls: Vec<String> = urls
            .into_iter()
            .filter(|u| u.len() <= 256 && (u.starts_with("stun:") || u.starts_with("turn:") || u.starts_with("turns:")))
            .filter(|u| {
                let hostport = u.split('?').next().unwrap_or("");
                !hostport.ends_with(":53")
            })
            .take(4)
            .collect();
        if urls.is_empty() {
            continue;
        }
        let username = s["username"].as_str().filter(|x| x.len() <= 256).map(str::to_string);
        let credential = s["credential"].as_str().filter(|x| x.len() <= 512).map(str::to_string);
        out.push(IceServer { urls, username, credential });
    }
    out
}

#[cfg(test)]
#[path = "tests/turn.rs"]
mod tests;
