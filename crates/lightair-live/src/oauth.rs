//! Official sign-in (OAuth) where a platform offers it, as OBS does: Lightair's own registered
//! app on each platform, the person signing in in their own browser. Where signed in this way,
//! Lightair uses the platform's official API (official.rs); elsewhere the signed-in pages.
//!
//! - **YouTube** (Google): authorization code with PKCE to a loopback address
//!   (`http://127.0.0.1:<port>`), Google's flow for desktop apps. Google's "Desktop app"
//!   clients come with a secret that isn't secret (it ships in every copy); it's sent too.
//! - **Twitch**: the device code flow (Twitch's flow for public clients): the browser opens
//!   twitch.tv/activate with the code filled in; no secret in the app.
//! - **Kick**: authorization code with PKCE through shroudy (shroudy.rs), the owner's broker that
//!   holds Lightair's Kick secret, so no copy of Lightair carries it: Kick sends the browser to
//!   shroudy's callback, which sends it on to `http://127.0.0.1:47801/callback` (the desktop) or
//!   `app.lightair.live:/oauth/kick` (Lightair Live), as the state names; the code is exchanged
//!   and refreshed at shroudy. With `LIGHTAIR_KICK_CLIENT_ID` (and `_SECRET`) set when Lightair
//!   runs, straight to Kick at the loopback address that app registered.
//! - **X**: authorization code with PKCE (its Livestream API), to
//!   `http://127.0.0.1:47802/callback`; a public ("Native App") client, or with its secret as
//!   HTTP Basic for a confidential one.
//!
//! Each app's ids (but Kick's) come from the build (`LIGHTAIR_YOUTUBE_CLIENT_ID`, … set when building) or
//! the environment at run time; docs/official-apis.md says how to register them. Tokens are kept
//! by the app (the Keychain): [`set_store`].

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use base64::Engine;
use serde_json::{Value, json};

use crate::net;
use crate::shroudy::{self, Broker};

/// The platforms with an official sign-in Lightair supports.
pub const PROVIDERS: &[&str] = &["youtube", "twitch", "kick", "x"];

struct App {
    client_id: String,
    secret: Option<String>,
}

/// Apps set by the program itself (a phone app's own registrations): before the environment
/// and the build's.
static SET_APPS: parking_lot::Mutex<Vec<(String, String, Option<String>)>> = parking_lot::Mutex::new(Vec::new());

/// Uses `client_id` (and `secret`, where the platform wants one) for `provider` from now on, in
/// this process: a program with its own registration (Lightair Live's phone apps). Empty
/// forgets it.
pub fn set_app(provider: &str, client_id: &str, secret: Option<&str>) {
    let mut apps = SET_APPS.lock();
    apps.retain(|(p, _, _)| p != provider);
    if !client_id.trim().is_empty() {
        apps.push((
            provider.into(),
            client_id.trim().into(),
            secret.map(str::trim).filter(|s| !s.is_empty()).map(String::from),
        ));
    }
}

fn app(provider: &str) -> Option<App> {
    if let Some((_, id, secret)) = SET_APPS.lock().iter().find(|(p, _, _)| p == provider) {
        return Some(App { client_id: id.clone(), secret: secret.clone() });
    }
    let (id, secret) = match provider {
        "youtube" => (option_env!("LIGHTAIR_YOUTUBE_CLIENT_ID"), option_env!("LIGHTAIR_YOUTUBE_CLIENT_SECRET")),
        "twitch" => (option_env!("LIGHTAIR_TWITCH_CLIENT_ID"), None),
        // Lightair's own Kick app is at shroudy, which holds its secret ([`broker`])
        "kick" => (None, None),
        "x" => (option_env!("LIGHTAIR_X_CLIENT_ID"), option_env!("LIGHTAIR_X_CLIENT_SECRET")),
        _ => return None,
    };
    let var =
        |k: &str| std::env::var(format!("LIGHTAIR_{}_{k}", provider.to_uppercase())).ok().filter(|v| !v.is_empty());
    // the environment (for trying another app), then the build's
    let client_id = var("CLIENT_ID").or(id.map(String::from)).filter(|v| !v.is_empty())?;
    let secret = var("CLIENT_SECRET").or(secret.map(String::from));
    Some(App { client_id, secret: secret.filter(|v| !v.is_empty()) })
}

/// Whether this copy of Lightair has `provider`'s app (an id to sign in with, or shroudy).
pub fn available(provider: &str) -> bool {
    app(provider).is_some() || broker(provider).is_some()
}

/// Where `provider`'s sign-in goes through shroudy (shroudy.rs): Kick, unless another Kick app
/// is set (`LIGHTAIR_KICK_CLIENT_ID` at run time).
fn broker(provider: &str) -> Option<Broker> {
    (provider == "kick" && app(provider).is_none()).then(Broker::kick)
}

type Get = Box<dyn Fn(&str) -> Option<String> + Send + Sync>;
type Set = Box<dyn Fn(&str, &str) + Send + Sync>;
static STORE: OnceLock<(Get, Set)> = OnceLock::new();

/// Where tokens are kept (the app's Keychain), by name ("oauth-youtube"; empty: forget it).
pub fn set_store(get: Get, set: Set) {
    let _ = STORE.set((get, set));
}

fn load(provider: &str) -> Option<Value> {
    let (get, _) = STORE.get()?;
    serde_json::from_str(&get(&format!("oauth-{provider}"))?).ok()
}

fn save(provider: &str, v: &Value) {
    if let Some((_, set)) = STORE.get() {
        set(&format!("oauth-{provider}"), &v.to_string());
    }
}

/// Something else kept with the sign-ins (X's title for the next broadcast).
pub fn kept(name: &str) -> Option<String> {
    let (get, _) = STORE.get()?;
    get(name).filter(|v| !v.is_empty())
}

pub fn keep(name: &str, value: &str) {
    if let Some((_, set)) = STORE.get() {
        set(name, value);
    }
}

/// Signs out (forgets the token).
pub fn forget(provider: &str) {
    if let Some((_, set)) = STORE.get() {
        set(&format!("oauth-{provider}"), "");
    }
}

/// Who is signed in officially on `provider`: (id, name).
pub fn account(provider: &str) -> Option<(String, String)> {
    let v = load(provider)?;
    Some((v["id"].as_str()?.to_string(), v["name"].as_str().unwrap_or("").to_string()))
}

fn now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

fn random(n: usize) -> Vec<u8> {
    let mut b = vec![0u8; n];
    let _ = getrandom::fill(&mut b);
    b
}

fn b64url(b: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b)
}

fn form(fields: &[(&str, &str)]) -> String {
    fields.iter().map(|(k, v)| format!("{k}={}", encode(v))).collect::<Vec<_>>().join("&")
}

pub(crate) fn encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

pub(crate) fn post_form(url: &str, fields: &[(&str, &str)]) -> Result<Value, String> {
    post_form_as(url, fields, None)
}

/// With `basic` (client id, secret): HTTP Basic, as X wants from confidential clients.
fn post_form_as(url: &str, fields: &[(&str, &str)], basic: Option<(&str, &str)>) -> Result<Value, String> {
    let mut req = net::agent()
        .post(url)
        .header("Content-Type", "application/x-www-form-urlencoded")
        .header("Accept", "application/json");
    let auth;
    if let Some((id, secret)) = basic {
        auth = format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode(format!("{}:{}", encode(id), encode(secret)))
        );
        req = req.header("Authorization", &auth);
    }
    let mut res = req.send(form(fields)).map_err(|e| e.to_string())?;
    let text = res.body_mut().read_to_string().unwrap_or_default();
    serde_json::from_str(&text).map_err(|_| format!("{url}: {}", text.chars().take(200).collect::<String>()))
}

/// Opens `url` in the person's own browser (Google turns away embedded ones).
pub fn open_browser(url: &str) {
    // (phones open the sign-in sheet themselves: Lightair Live's apps)
    #[cfg(not(any(target_os = "macos", windows)))]
    let _ = url;
    #[cfg(target_os = "macos")]
    let _ = std::process::Command::new("/usr/bin/open").arg(url).spawn();
    #[cfg(windows)]
    let _ = std::process::Command::new("rundll32").args(["url.dll,FileProtocolHandler", url]).spawn();
}

/// The browser's request that brought a code back, by its sign-in's state: held open until the
/// sign-in is finished, so its page can say how it went ([`answer_held`]).
static HELD: Mutex<Vec<(String, TcpStream)>> = Mutex::new(Vec::new());

/// Waits for the browser to come back to `listener` with `?code=…&state=…`: the code. The tab
/// that brought it waits for [`answer_held`]; one that came back cancelled is answered at once.
fn wait_for_code(listener: &TcpListener, state: &str, timeout: Duration) -> Result<String, String> {
    listener.set_nonblocking(true).map_err(|e| e.to_string())?;
    let started = Instant::now();
    loop {
        if started.elapsed() > timeout {
            return Err("the sign-in wasn't finished in time".into());
        }
        let mut stream = match listener.accept() {
            Ok((s, _)) => s,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(200));
                continue;
            }
            Err(e) => return Err(e.to_string()),
        };
        let _ = stream.set_nonblocking(false);
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let mut buf = vec![0u8; 8192];
        let n = stream.read(&mut buf).unwrap_or(0);
        let req = String::from_utf8_lossy(&buf[..n]).to_string();
        let path = req.split_whitespace().nth(1).unwrap_or("");
        let query = path.split_once('?').map(|(_, q)| q).unwrap_or("");
        let param = |k: &str| query.split('&').find_map(|kv| kv.strip_prefix(&format!("{k}="))).map(decode);
        match (param("code"), param("state"), param("error")) {
            (Some(code), Some(s), _) if s == state => {
                HELD.lock().unwrap_or_else(|e| e.into_inner()).push((state.to_string(), stream));
                return Ok(code);
            }
            (_, Some(s), Some(e)) if s == state => {
                respond(&mut stream, 200, &landing(None, "", "The sign-in was cancelled."));
                return Err(format!("the sign-in was cancelled ({e})"));
            }
            // something else (the browser's icon, an old tab): not this sign-in
            _ => respond(&mut stream, 404, ""),
        }
    }
}

/// Answers the tab held for the sign-in `state` with how it went: the account's name, or why
/// not. Nothing when no tab is held (the code came another way).
fn answer_held(state: &str, provider: &str, result: &Result<String, String>) {
    let held = {
        let mut held = HELD.lock().unwrap_or_else(|e| e.into_inner());
        held.iter().position(|(s, _)| s == state).map(|i| held.swap_remove(i).1)
    };
    let Some(mut stream) = held else { return };
    let page = match result {
        Ok(name) => landing(Some(name), provider, ""),
        Err(e) => landing(None, provider, &sentence(e)),
    };
    respond(&mut stream, 200, &page);
}

fn respond(stream: &mut TcpStream, status: u16, body: &str) {
    let reason = if status == 200 { "OK" } else { "Not Found" };
    let kind = if body.is_empty() { "text/plain" } else { "text/html; charset=utf-8" };
    let _ = write!(
        stream,
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nCache-Control: no-store\r\n\
         Content-Security-Policy: default-src 'none'; style-src 'unsafe-inline'\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
}

/// "the sign-in was cancelled" → "The sign-in was cancelled." (a reason as a sentence).
fn sentence(e: &str) -> String {
    let e = e.trim();
    let mut c = e.chars();
    let mut out: String = c.next().map(|f| f.to_uppercase().chain(c).collect()).unwrap_or_default();
    if !out.ends_with(['.', '!', '?']) {
        out.push('.');
    }
    out
}

fn escape(s: &str) -> String {
    s.chars()
        .map(|c| match c {
            '&' => "&amp;".to_string(),
            '<' => "&lt;".to_string(),
            '>' => "&gt;".to_string(),
            '"' => "&quot;".to_string(),
            '\'' => "&#39;".to_string(),
            c => c.to_string(),
        })
        .collect()
}

/// The page the browser shows when it comes back to Lightair: signed in to `provider` as `name`
/// (`Some`), or not, and why (`reason`). Self-contained (no fonts, scripts or images to load),
/// light or dark as the system is, centred at any size.
fn landing(name: Option<&str>, provider: &str, reason: &str) -> String {
    let platform = match provider {
        "youtube" => "YouTube",
        "twitch" => "Twitch",
        "kick" => "Kick",
        "x" => "X",
        _ => "",
    };
    let to = if platform.is_empty() { String::new() } else { format!(" to {platform}") };
    let (title, icon, title_text, sub, next) = match name {
        Some(name) => (
            "Signed in",
            LANDING_OK,
            format!("Signed in{to}"),
            if name.is_empty() {
                "Your account is connected.".to_string()
            } else {
                format!("as <b>{}</b>", escape(name))
            },
            "You can close this tab and go back to Lightair.",
        ),
        None => (
            "Didn't sign in",
            LANDING_ERROR,
            format!("Didn't sign in{to}"),
            escape(reason),
            "Go back to Lightair and try again.",
        ),
    };
    format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\
         <meta name=\"color-scheme\" content=\"light dark\"><title>{title} · Lightair</title>\
         <style>{LANDING_STYLE}</style></head><body><main class=\"card\">{LANDING_MARK}\
         <h1>{icon}<span>{title_text}</span></h1><p class=\"sub\">{sub}</p><p class=\"next\">{next}</p>\
         </main></body></html>"
    )
}

const LANDING_STYLE: &str = "\
:root{--bg:#FFFFFF;--card:#F7F7F8;--line:#DADADF;--text:#17171A;--soft:#54545D;--ok:#12A150;--err:#DC2626;--on:#FFFFFF;--tile:#141414}\
@media (prefers-color-scheme:dark){:root{--bg:#141414;--card:#1B1B1C;--line:#2A2A2D;--text:#EDEDED;--soft:#A1A1A6;--ok:#34D399;--err:#F87171;--on:#0E0E0F;--tile:#262628}}\
*{box-sizing:border-box}html,body{height:100%;margin:0}\
body{display:flex;align-items:center;justify-content:center;padding:24px;background:var(--bg);color:var(--text);\
font:15px/1.5 -apple-system,BlinkMacSystemFont,\"Segoe UI\",system-ui,sans-serif;-webkit-font-smoothing:antialiased}\
.card{width:100%;max-width:400px;padding:32px 32px 28px;border-radius:14px;background:var(--card);border:1px solid var(--line);text-align:center}\
.mark{display:block;width:56px;height:56px;margin:0 auto 24px}\
h1{margin:0;font-size:20px;line-height:28px;font-weight:600;letter-spacing:-0.01em;text-wrap:balance}\
.icon{display:inline-block;width:20px;height:20px;margin-right:10px;vertical-align:-3px}\
@media (max-width:380px){body{padding:16px}.card{padding:28px 20px 24px}}\
.sub{margin:6px 0 0;font-size:15px;line-height:22px;color:var(--soft);overflow-wrap:anywhere}.sub b{color:var(--text);font-weight:600}\
.next{margin:24px 0 0;padding-top:20px;border-top:1px solid var(--line);font-size:13px;line-height:20px;color:var(--soft)}";

/// Lightair's mark (its tile follows the colour scheme).
const LANDING_MARK: &str = "<svg class=\"mark\" viewBox=\"100 100 824 824\" aria-hidden=\"true\">\
<path d=\"M627.36 100C731.19 100 783.11 100 822.77 120.21A185.4 185.4 0 0 1 903.79 201.23C924 240.89 924 292.81 924 396.64L924 627.36C924 731.19 924 783.11 903.79 822.77A185.4 185.4 0 0 1 822.77 903.79C783.11 924 731.19 924 627.36 924L396.64 924C292.81 924 240.89 924 201.23 903.79A185.4 185.4 0 0 1 120.21 822.77C100 783.11 100 731.19 100 627.36L100 396.64C100 292.81 100 240.89 120.21 201.23A185.4 185.4 0 0 1 201.23 120.21C240.89 100 292.81 100 396.64 100Z\" fill=\"var(--tile)\"/>\
<rect x=\"306\" y=\"273.04\" width=\"164.8\" height=\"477.92\" rx=\"82.4\" fill=\"#fff\"/>\
<rect x=\"306\" y=\"586.16\" width=\"412\" height=\"164.8\" rx=\"82.4\" fill=\"#fff\"/>\
<circle cx=\"639.72\" cy=\"380.16\" r=\"103\" fill=\"#FF3B4A\"/></svg>";

const LANDING_OK: &str = "<svg class=\"icon\" viewBox=\"0 0 20 20\" aria-hidden=\"true\"><circle cx=\"10\" cy=\"10\" r=\"10\" fill=\"var(--ok)\"/>\
<path d=\"M5.8 10.4l2.7 2.7 5.7-5.9\" fill=\"none\" stroke=\"var(--on)\" stroke-width=\"2\" stroke-linecap=\"round\" stroke-linejoin=\"round\"/></svg>";

const LANDING_ERROR: &str = "<svg class=\"icon\" viewBox=\"0 0 20 20\" aria-hidden=\"true\"><circle cx=\"10\" cy=\"10\" r=\"10\" fill=\"var(--err)\"/>\
<path d=\"M10 5.5v5.5\" stroke=\"var(--on)\" stroke-width=\"2\" stroke-linecap=\"round\"/><circle cx=\"10\" cy=\"14.4\" r=\"1.2\" fill=\"var(--on)\"/></svg>";

pub(crate) fn decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'%' if i + 2 < b.len() => {
                out.push(u8::from_str_radix(std::str::from_utf8(&b[i + 1..i + 3]).unwrap_or("00"), 16).unwrap_or(b'?'));
                i += 3;
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// What signing in asks the person to do now (shown while it waits): Twitch's code to check.
pub type Prompt = Box<dyn Fn(&str) + Send>;

/// Signs in to `provider` (opens the browser, waits up to five minutes): the account's name.
pub fn sign_in(provider: &str, prompt: Prompt) -> Result<String, String> {
    if !available(provider) {
        return Err(format!("this copy of Lightair has no {provider} app to sign in with (docs/official-apis.md)"));
    }
    match provider {
        "twitch" => twitch_device(&prompt),
        "youtube" | "kick" | "x" => code_flow(provider, &prompt),
        other => Err(format!("no official sign-in for {other}")),
    }
}

/// A sign-in under way by the authorization code flow: what's needed to finish it.
#[derive(Debug, Clone)]
pub struct Pending {
    pub provider: String,
    pub redirect: String,
    pub state: String,
    verifier: String,
    /// Through shroudy: where the code is exchanged.
    broker: Option<Broker>,
}

/// A PKCE pair (RFC 7636, S256): the verifier and its challenge.
fn pkce() -> (String, String) {
    use sha2::Digest;
    let verifier = b64url(&random(48));
    let challenge = b64url(&sha2::Sha256::digest(verifier.as_bytes()));
    (verifier, challenge)
}

/// The first step of the authorization code flow with PKCE: the page to open (in the browser,
/// or a phone's sign-in sheet) and what finishing it needs. `redirect` is where the platform
/// sends the browser back (registered with the app).
pub fn authorize(provider: &str, redirect: &str) -> Result<(String, Pending), String> {
    if let Some(broker) = broker(provider) {
        return authorize_via(provider, &broker, redirect);
    }
    let app = app(provider).ok_or_else(|| format!("no {provider} app to sign in with (docs/official-apis.md)"))?;
    let (verifier, challenge) = pkce();
    let state = b64url(&random(16));
    let (auth, scope) = match provider {
        "youtube" => ("https://accounts.google.com/o/oauth2/v2/auth", "https://www.googleapis.com/auth/youtube"),
        "x" => {
            ("https://x.com/i/oauth2/authorize", "broadcast.read broadcast.write tweet.read users.read offline.access")
        }
        "kick" => (
            "https://id.kick.com/oauth/authorize",
            "user:read channel:read channel:write chat:write moderation:ban streamkey:read",
        ),
        other => return Err(format!("no sign-in page for {other}")),
    };
    let mut url = format!(
        "{auth}?response_type=code&client_id={}&redirect_uri={}&scope={}&code_challenge={challenge}&code_challenge_method=S256&state={state}",
        encode(&app.client_id),
        encode(redirect),
        encode(scope)
    );
    if provider == "youtube" {
        url.push_str("&access_type=offline&prompt=consent");
    }
    Ok((url, Pending { provider: provider.into(), redirect: redirect.into(), state, verifier, broker: None }))
}

/// The first step of a sign-in through `broker` (shroudy, which holds the platform's secret):
/// shroudy's sign-in page and what finishing it needs. `redirect` is one of the return addresses
/// shroudy knows for `provider` ([`shroudy::KICK_RETURNS`]); the state names it.
pub fn authorize_via(provider: &str, broker: &Broker, redirect: &str) -> Result<(String, Pending), String> {
    let returns = match provider {
        "kick" => shroudy::KICK_RETURNS,
        other => return Err(format!("no sign-in through shroudy for {other}")),
    };
    let name = returns.iter().find(|(_, url)| *url == redirect).map(|(name, _)| *name).ok_or_else(|| {
        let known: Vec<_> = returns.iter().map(|(_, url)| *url).collect();
        format!("the sign-in service sends {provider} back only to {}, not {redirect}", known.join(" or "))
    })?;
    let (verifier, challenge) = pkce();
    let state = format!("{name}.{}", b64url(&random(16)));
    let url = broker.authorize_url(&state, &challenge);
    let pending =
        Pending { provider: provider.into(), redirect: redirect.into(), state, verifier, broker: Some(broker.clone()) };
    Ok((url, pending))
}

/// Exchanges the code the platform sent back (checked against its state first): the token
/// answer, not yet kept.
pub fn exchange_code(pending: &Pending, code: &str, state: &str) -> Result<Value, String> {
    if state != pending.state {
        return Err("that sign-in came back for another request; try again".into());
    }
    let provider = pending.provider.as_str();
    if let Some(broker) = &pending.broker {
        return broker.exchange(code, &pending.verifier);
    }
    let app = app(provider).ok_or_else(|| format!("no {provider} app to sign in with"))?;
    let fields = vec![
        ("grant_type", "authorization_code"),
        ("client_id", app.client_id.as_str()),
        ("code", code),
        ("code_verifier", pending.verifier.as_str()),
        ("redirect_uri", pending.redirect.as_str()),
    ];
    let v = exchange(provider, &app, token_url(provider), fields)?;
    if v["access_token"].as_str().is_none() {
        return Err(format!(
            "{provider} didn't give a token: {}",
            v["error_description"].as_str().or(v["error"].as_str()).unwrap_or("")
        ));
    }
    Ok(v)
}

/// Finishes a sign-in with the code the platform sent back (checked against its state):
/// exchanges it, finds who signed in and keeps the token. The account's name.
pub fn complete(pending: &Pending, code: &str, state: &str) -> Result<String, String> {
    keep_token(&pending.provider, exchange_code(pending, code, state)?).map_err(|e| unanswered(&pending.provider, e))
}

/// A platform that didn't answer, said so with what to try (its name blocked by the network:
/// encrypted DNS gets past that).
fn unanswered(provider: &str, e: String) -> String {
    let lower = e.to_ascii_lowercase();
    if !(lower.contains("timeout") || lower.contains("timed out") || lower.contains("host not found")) {
        return e;
    }
    let name = match provider {
        "youtube" => "YouTube",
        "twitch" => "Twitch",
        "kick" => "Kick",
        "x" => "X",
        other => other,
    };
    format!("{name} didn't answer. If this network blocks it, choose encrypted DNS in Lightair's Settings › Streaming")
}

/// A token answer kept, with when it runs out and who it's for: the account's name.
fn keep_token(provider: &str, token: Value) -> Result<String, String> {
    let mut record = token;
    record["expires_at"] = json!(now() + record["expires_in"].as_i64().unwrap_or(3600));
    let (id, name) = whoami(provider, record["access_token"].as_str().unwrap_or(""))?;
    record["id"] = json!(id);
    record["name"] = json!(name);
    save(provider, &record);
    Ok(name)
}

fn code_flow(provider: &str, prompt: &Prompt) -> Result<String, String> {
    let fixed = match provider {
        "kick" => Some(47801),
        "x" => Some(47802),
        _ => None,
    };
    let port: u16 = match fixed {
        // shroudy sends the browser back to the one address it knows
        Some(default) if broker(provider).is_some() => default,
        Some(default) => std::env::var(format!("LIGHTAIR_{}_REDIRECT_PORT", provider.to_uppercase()))
            .ok()
            .and_then(|p| p.parse().ok())
            .unwrap_or(default),
        None => 0,
    };
    let listener = TcpListener::bind(("127.0.0.1", port)).map_err(|e| format!("couldn't wait for the browser: {e}"))?;
    let port = listener.local_addr().map_err(|e| e.to_string())?.port();
    let redirect =
        if fixed.is_some() { format!("http://127.0.0.1:{port}/callback") } else { format!("http://127.0.0.1:{port}") };
    let (url, pending) = authorize(provider, &redirect)?;
    prompt("Finish signing in in your browser…");
    open_browser(&url);
    let code = wait_for_code(&listener, &pending.state, Duration::from_secs(300))?;
    let result = complete(&pending, &code, &pending.state.clone());
    answer_held(&pending.state, provider, &result);
    result
}

/// Twitch's device code flow, started: the code to show and the page to open.
#[derive(Debug, Clone)]
pub struct Device {
    pub user_code: String,
    pub uri: String,
    device_code: String,
    every: Duration,
    until: Instant,
}

const TWITCH_SCOPES: &str = "channel:manage:broadcast user:write:chat user:read:chat moderator:manage:banned_users moderator:manage:chat_messages \
                  channel:read:redemptions channel:edit:commercial channel:manage:polls channel:manage:predictions channel:manage:raids \
                  moderator:manage:shoutouts clips:edit channel:read:stream_key moderator:read:followers \
                  channel:read:subscriptions bits:read";

/// Starts Twitch's device code flow (its flow for public clients: no redirect, no secret).
pub fn device_start() -> Result<Device, String> {
    let app = app("twitch").ok_or("no twitch app to sign in with (docs/official-apis.md)")?;
    let v =
        post_form("https://id.twitch.tv/oauth2/device", &[("client_id", &app.client_id), ("scopes", TWITCH_SCOPES)])?;
    let (Some(device), Some(code), Some(uri)) =
        (v["device_code"].as_str(), v["user_code"].as_str(), v["verification_uri"].as_str())
    else {
        return Err(format!("Twitch didn't start the sign-in: {}", v["message"].as_str().unwrap_or("")));
    };
    Ok(Device {
        user_code: code.into(),
        uri: uri.into(),
        device_code: device.into(),
        every: Duration::from_secs(v["interval"].as_u64().unwrap_or(5)),
        until: Instant::now() + Duration::from_secs(v["expires_in"].as_u64().unwrap_or(1800).min(1800)),
    })
}

/// Waits for the person to authorize the device code (blocks; up to 30 min): the account's
/// name. `go_on` false stops waiting.
pub fn device_wait(d: &Device, go_on: &dyn Fn() -> bool) -> Result<String, String> {
    let app = app("twitch").ok_or("no twitch app to sign in with")?;
    while Instant::now() < d.until {
        std::thread::sleep(d.every);
        if !go_on() {
            return Err("stopped".into());
        }
        let t = post_form(
            "https://id.twitch.tv/oauth2/token",
            &[
                ("client_id", &app.client_id),
                ("scopes", TWITCH_SCOPES),
                ("device_code", &d.device_code),
                ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
            ],
        )?;
        if t["access_token"].is_string() {
            return keep_token("twitch", t);
        }
        match t["message"].as_str().unwrap_or("") {
            "authorization_pending" => continue,
            m => return Err(format!("Twitch: {m}")),
        }
    }
    Err("the sign-in wasn't finished in time".into())
}

fn twitch_device(prompt: &Prompt) -> Result<String, String> {
    let d = device_start()?;
    prompt(&format!("Check that Twitch shows the code {}, then Authorize", d.user_code));
    open_browser(&d.uri);
    device_wait(&d, &|| true)
}

fn token_url(provider: &str) -> &'static str {
    match provider {
        "youtube" => "https://oauth2.googleapis.com/token",
        "twitch" => "https://id.twitch.tv/oauth2/token",
        "x" => "https://api.x.com/2/oauth2/token",
        _ => "https://id.kick.com/oauth/token",
    }
}

/// A token request: the secret in the form, or (X) as HTTP Basic.
fn exchange<'a>(provider: &str, app: &'a App, url: &str, mut fields: Vec<(&'a str, &'a str)>) -> Result<Value, String> {
    match (&app.secret, provider) {
        (Some(s), "x") => post_form_as(url, &fields, Some((&app.client_id, s))),
        (Some(s), _) => {
            fields.push(("client_secret", s.as_str()));
            post_form(url, &fields)
        }
        (None, _) => post_form(url, &fields),
    }
}

/// The signed-in account: (id, name).
fn whoami(provider: &str, token: &str) -> Result<(String, String), String> {
    let agent = net::agent();
    let auth = format!("Bearer {token}");
    let get = |url: &str, extra: Option<(&str, &str)>| -> Result<Value, String> {
        let mut req = agent.get(url).header("Authorization", &auth);
        if let Some((k, v)) = extra {
            req = req.header(k, v);
        }
        let mut res = req.call().map_err(|e| e.to_string())?;
        serde_json::from_str(&res.body_mut().read_to_string().unwrap_or_default()).map_err(|e| e.to_string())
    };
    match provider {
        "youtube" => {
            let v = get("https://www.googleapis.com/youtube/v3/channels?part=snippet&mine=true", None)?;
            let c = &v["items"][0];
            Ok((
                c["id"].as_str().ok_or("that Google account has no YouTube channel")?.to_string(),
                c["snippet"]["title"].as_str().unwrap_or("").to_string(),
            ))
        }
        "twitch" => {
            let client = app("twitch").map(|a| a.client_id).unwrap_or_default();
            let v = get("https://api.twitch.tv/helix/users", Some(("Client-Id", &client)))?;
            let u = &v["data"][0];
            Ok((
                u["id"].as_str().ok_or("Twitch didn't say who signed in")?.to_string(),
                u["login"].as_str().unwrap_or("").to_string(),
            ))
        }
        "x" => {
            let v = get("https://api.x.com/2/users/me", None)?;
            let u = &v["data"];
            Ok((
                u["id"].as_str().ok_or("X didn't say who signed in")?.to_string(),
                u["username"].as_str().unwrap_or("").to_string(),
            ))
        }
        _ => {
            let v = get("https://api.kick.com/public/v1/users", None)?;
            let u = &v["data"][0];
            let id = u["user_id"]
                .as_u64()
                .map(|n| n.to_string())
                .or_else(|| u["user_id"].as_str().map(String::from))
                .ok_or("Kick didn't say who signed in")?;
            Ok((id, u["name"].as_str().unwrap_or("").to_string()))
        }
    }
}

/// A token for `provider`'s API, refreshed when it's about to run out; None when not signed in
/// officially.
pub fn token(provider: &str) -> Option<String> {
    let mut v = load(provider)?;
    if v["expires_at"].as_i64().unwrap_or(0) - 60 > now() {
        return v["access_token"].as_str().map(String::from);
    }
    let refresh = v["refresh_token"].as_str()?.to_string();
    let t = match broker(provider) {
        Some(broker) => broker.refresh(&refresh).ok()?,
        None => {
            let app = app(provider)?;
            let fields = vec![
                ("grant_type", "refresh_token"),
                ("client_id", app.client_id.as_str()),
                ("refresh_token", refresh.as_str()),
            ];
            exchange(provider, &app, token_url(provider), fields).ok()?
        }
    };
    let access = t["access_token"].as_str()?.to_string();
    v["access_token"] = json!(access);
    if let Some(r) = t["refresh_token"].as_str() {
        v["refresh_token"] = json!(r);
    }
    v["expires_at"] = json!(now() + t["expires_in"].as_i64().unwrap_or(3600));
    save(provider, &v);
    Some(access)
}

/// The app's id on `provider` (Twitch's API wants it with every call).
pub fn client_id(provider: &str) -> Option<String> {
    app(provider).map(|a| a.client_id)
}

#[cfg(test)]
mod tests {
    use super::{Broker, authorize, authorize_via, exchange_code, shroudy};

    const DESKTOP: &str = "http://127.0.0.1:47801/callback";

    /// The sign-in page and its query, decoded.
    fn page(url: &str) -> (&str, Vec<(String, String)>) {
        let (page, q) = url.split_once('?').unwrap();
        let q = q.split('&').map(|kv| kv.split_once('=').unwrap()).map(|(k, v)| (k.into(), super::decode(v))).collect();
        (page, q)
    }

    fn get<'a>(q: &'a [(String, String)], k: &str) -> &'a str {
        q.iter().find(|(key, _)| key == k).map(|(_, v)| v.as_str()).unwrap_or_else(|| panic!("no {k} in {q:?}"))
    }

    /// No Kick secret in any copy of Lightair: the sign-in page is shroudy's, which adds the
    /// client id; the app gives only PKCE's challenge and a state naming where to come back.
    #[test]
    fn kick_signs_in_at_shroudy_with_nothing_secret() {
        let (url, pending) = authorize("kick", DESKTOP).unwrap();
        let (at, q) = page(&url);
        assert_eq!(at, format!("{}/authorize", shroudy::KICK));
        let mut keys: Vec<_> = q.iter().map(|(k, _)| k.as_str()).collect();
        keys.sort();
        assert_eq!(keys, ["code_challenge", "code_challenge_method", "state"], "{url}");
        assert_eq!(get(&q, "code_challenge_method"), "S256");
        let state = get(&q, "state");
        assert_eq!(state, pending.state);
        assert!(state.strip_prefix("desktop.").is_some_and(|nonce| nonce.len() >= 16), "{state}");
    }

    /// shroudy sends the browser back to the address the state names: the phone's, or none.
    #[test]
    fn the_state_names_where_the_browser_comes_back() {
        let (_, pending) = authorize("kick", "app.lightair.live:/oauth/kick").unwrap();
        assert!(pending.state.starts_with("phone."), "{}", pending.state);
        let err = authorize("kick", "http://127.0.0.1:9/elsewhere").unwrap_err();
        assert!(err.contains("http://127.0.0.1:47801/callback"), "says where it can come back: {err}");
    }

    /// The code is exchanged at shroudy with the verifier of the challenge the sign-in page
    /// got (PKCE), and never a client id or secret.
    #[test]
    fn the_code_is_exchanged_at_shroudy_with_its_verifier() {
        use sha2::Digest;
        let (base, got) =
            shroudy::fake::shroudy(200, r#"{"access_token":"a1","refresh_token":"r1","expires_in":3600}"#);
        let (url, pending) = authorize_via("kick", &Broker::at(&base), DESKTOP).unwrap();
        let (_, q) = page(&url);
        let token = exchange_code(&pending, "c0de", get(&q, "state")).unwrap();
        assert_eq!(token["access_token"], "a1");
        let req = got.recv().unwrap();
        assert_eq!((req.method.as_str(), req.path.as_str()), ("POST", "/v1/lightair/oauth/kick/token"));
        assert_eq!(req.header("content-type"), Some("application/x-www-form-urlencoded"));
        let form = req.form();
        assert_eq!(get(&form, "grant_type"), "authorization_code");
        assert_eq!(get(&form, "code"), "c0de");
        let verifier = get(&form, "code_verifier");
        let challenge = super::b64url(&sha2::Sha256::digest(verifier.as_bytes()));
        assert_eq!(challenge, get(&q, "code_challenge"), "the verifier answers the challenge");
        assert!(form.iter().all(|(k, _)| k != "client_secret" && k != "client_id"), "{form:?}");
    }

    /// A code that came back for another sign-in isn't exchanged at all.
    #[test]
    fn a_code_for_another_sign_in_is_refused_before_asking_shroudy() {
        // nothing listens here: asking would fail differently
        let (_, pending) =
            authorize_via("kick", &Broker::at("http://127.0.0.1:9/v1/lightair/oauth/kick"), DESKTOP).unwrap();
        let err = exchange_code(&pending, "c0de", "desktop.someone-else").unwrap_err();
        assert!(err.contains("another request"), "{err}");
    }

    #[test]
    fn query_values_round_trip() {
        assert_eq!(super::encode("a b&c/é"), "a%20b%26c%2F%C3%A9");
        assert_eq!(super::decode("a%20b%26c%2F%C3%A9+x"), "a b&c/é x");
    }

    /// The browser coming back: the code is taken only with the right state.
    #[test]
    fn the_browser_brings_the_code_back() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for path in ["/favicon.ico", "/?code=wrong&state=nope", "/?code=4%2Fabc&state=s1"] {
                let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
                write!(s, "GET {path} HTTP/1.1\r\nHost: x\r\n\r\n").unwrap();
                let mut out = String::new();
                let _ = s.read_to_string(&mut out);
            }
        });
        assert_eq!(super::wait_for_code(&listener, "s1", std::time::Duration::from_secs(5)).unwrap(), "4/abc");
    }
}
