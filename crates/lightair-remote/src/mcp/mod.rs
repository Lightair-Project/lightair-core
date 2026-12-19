//! The Model Context Protocol (Streamable HTTP) at `/mcp`: Lightair as tools an agent can call,
//! resources it can read and watch, and prompts. Each tool is one of Lightair's methods (or one
//! per `action`) with the same arguments; the screenshot and the Editor's snapshot come back as
//! images.
//!
//! - `POST /mcp` answers as JSON, or as a stream of events when Lightair must ask the person
//!   first: an on-air action from an agent (going live, ending the stream, switching the program
//!   while live, removing a scene) sends `elicitation/create` to a client that can ask, then the
//!   tool's answer. A client that can't ask has the person asked in Lightair's own window.
//! - `GET /mcp` is a session's stream of `notifications/resources/updated` for the resources it
//!   subscribed to.
//! - `DELETE /mcp` ends a session.
//!
//! Sessions (`Mcp-Session-Id`, given by `initialize`) are optional: a client that sends none is
//! answered as before, without subscriptions or elicitation.

mod resources;
mod tools;

use std::collections::{HashMap, HashSet};
use std::io;
use std::net::TcpStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde_json::{Value, json};

use crate::http::{self, Request};
use crate::rpc::{self, error};
use crate::{Confirm, ErrorKind, Shared};

pub use tools::tool_table;

/// Protocol versions this server speaks (newest first).
const VERSIONS: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

/// How long the person has to answer an agent's question about an on-air action.
const ASK_WITHIN: Duration = Duration::from_secs(120);

/// How often a quiet stream says it's still there.
const KEEP_ALIVE: Duration = Duration::from_secs(15);

/// A session nobody used for this long is forgotten.
const SESSION_IDLE: Duration = Duration::from_secs(24 * 3600);

const INSTRUCTIONS: &str = "Lightair is a live-production studio (like OBS). A workspace has scenes; \
each scene has objects (layers) drawn back to front on the canvas; most objects show a source \
(camera, display capture, image, text, browser, widget, …) whose settings say what it shows; sounds \
have mixer tracks. The program scene is what's on air and recorded. Start with get_state to see \
scenes, objects, tracks and outputs; use screenshot to see the program. Scenes, objects, \
sources and tracks are named by id or by name. Positions and sizes are in canvas pixels \
(get_state lists canvases). Every change to the workspace is undoable (undo). Going live, ending \
the stream, switching the program while live and removing a scene ask the person first unless \
they allowed agents to in Settings › Remote API; a refusal means they said no. Before going live, \
the preflight prompt checks what's ready. The resources lightair://state, lightair://outputs, \
lightair://chat, lightair://issues and lightair://stats can be read and subscribed to. The Editor \
(tools named editor_*) edits video projects on timelines; editor_snapshot shows a frame of its \
canvas, and editor_compositions adds web compositions (HTML you write) as clips.";

/// The bearer password, if one is asked.
pub(crate) fn authorized(req: &Request, shared: &Shared) -> bool {
    shared.password_ok(rpc::bearer(req))
}

/// MCP clients' sessions.
#[derive(Default)]
pub(crate) struct Sessions {
    map: Mutex<HashMap<String, Arc<Session>>>,
}

pub(crate) struct Session {
    /// The client answers `elicitation/create`.
    elicit: bool,
    /// Resources it watches (their URIs).
    subscribed: Mutex<HashSet<String>>,
    /// Questions sent to it, by request id, waiting for its answer.
    waiting: Mutex<HashMap<String, crossbeam_channel::Sender<Value>>>,
    next: AtomicU64,
    used: Mutex<Instant>,
    /// Bumped by each `GET`, so an older stream of this session ends.
    stream: AtomicU64,
}

impl Sessions {
    fn start(&self, elicit: bool) -> String {
        let id = crate::random_b64(18).replace(['+', '/', '='], "");
        let session = Session {
            elicit,
            subscribed: Mutex::default(),
            waiting: Mutex::default(),
            next: AtomicU64::new(1),
            used: Mutex::new(Instant::now()),
            stream: AtomicU64::new(0),
        };
        let mut map = self.map.lock();
        map.retain(|_, s| s.used.lock().elapsed() < SESSION_IDLE);
        map.insert(id.clone(), Arc::new(session));
        id
    }

    fn get(&self, id: &str) -> Option<Arc<Session>> {
        let s = self.map.lock().get(id).cloned()?;
        *s.used.lock() = Instant::now();
        Some(s)
    }

    fn end(&self, id: &str) -> bool {
        self.map.lock().remove(id).is_some()
    }
}

/// One request on `/mcp` (already authorized). `Ok(true)`: the connection may carry another.
pub(crate) fn serve(stream: &mut TcpStream, req: &Request, shared: &Arc<Shared>, peer: &str) -> io::Result<bool> {
    let session_id = req.header("mcp-session-id").map(str::to_owned);
    let session = session_id.as_deref().and_then(|id| shared.mcp_sessions().get(id));
    if session_id.is_some() && session.is_none() && req.method != "POST" {
        http::respond(stream, 404, "text/plain", b"No such session: initialize again", &[])?;
        return Ok(false);
    }
    match req.method.as_str() {
        "POST" => post(stream, req, shared, session_id.as_deref(), session),
        "GET" => {
            let Some(session) = session else {
                http::respond(stream, 400, "text/plain", b"Send initialize first and give its Mcp-Session-Id", &[])?;
                return Ok(false);
            };
            listen(stream, shared, &session, peer)?;
            Ok(false)
        }
        "DELETE" => {
            let ended = session_id.is_some_and(|id| shared.mcp_sessions().end(&id));
            http::respond(stream, if ended { 200 } else { 404 }, "text/plain", b"", &[])?;
            Ok(ended)
        }
        _ => {
            http::respond(stream, 405, "text/plain", b"POST, GET or DELETE", &[("Allow", "POST, GET, DELETE")])?;
            Ok(false)
        }
    }
}

fn post(
    stream: &mut TcpStream,
    req: &Request,
    shared: &Arc<Shared>,
    session_id: Option<&str>,
    session: Option<Arc<Session>>,
) -> io::Result<bool> {
    let msg: Value = match serde_json::from_slice(&req.body) {
        Ok(m) => m,
        Err(e) => {
            let body = error(&Value::Null, rpc::PARSE, &e.to_string()).to_string();
            http::respond(stream, 200, "application/json", body.as_bytes(), &[])?;
            return Ok(true);
        }
    };
    // an unknown session must initialize again (anything but initialize itself)
    let initializing = msg.get("method").and_then(Value::as_str) == Some("initialize");
    if session_id.is_some() && session.is_none() && !initializing {
        http::respond(
            stream,
            404,
            "application/json",
            br#"{"jsonrpc":"2.0","id":null,"error":{"code":-32001,"message":"No such session: initialize again"}}"#,
            &[],
        )?;
        return Ok(false);
    }
    // answers to what we asked
    if let Some(s) = &session {
        let answers: Vec<&Value> = match &msg {
            Value::Array(b) => b.iter().filter(|m| m.get("method").is_none()).collect(),
            m if m.get("method").is_none() => vec![m],
            _ => vec![],
        };
        for a in answers {
            let key = a.get("id").map(Value::to_string).unwrap_or_default();
            if let Some(tx) = s.waiting.lock().remove(&key) {
                let _ = tx.send(a.clone());
            }
        }
    }
    if initializing {
        let elicit = msg.pointer("/params/capabilities/elicitation").is_some_and(|e| !e.is_null());
        let id = shared.mcp_sessions().start(elicit);
        let answer = one(msg, shared, &mut NoAsking).map(|v| v.to_string()).unwrap_or_default();
        http::respond(stream, 200, "application/json", answer.as_bytes(), &[("Mcp-Session-Id", &id)])?;
        return Ok(true);
    }
    // subscriptions belong to the session
    if let Some(s) = &session
        && let Some(method @ ("resources/subscribe" | "resources/unsubscribe")) =
            msg.get("method").and_then(Value::as_str)
    {
        let id = msg.get("id").cloned().unwrap_or(Value::Null);
        let params = msg.get("params").cloned().unwrap_or(json!({}));
        let answer = match subscription(s, method, &params) {
            Ok(r) => json!({"jsonrpc": "2.0", "id": id, "result": r}),
            Err((c, m)) => error(&id, c, &m),
        };
        http::respond(stream, 200, "application/json", answer.to_string().as_bytes(), &[])?;
        return Ok(true);
    }
    let streams = req.header("accept").is_some_and(|a| a.contains("text/event-stream"));
    let mut asker = Asker { stream, session: session.filter(|s| s.elicit && streams), started: false };
    let answer = match msg {
        // older clients may batch (and get no questions)
        Value::Array(batch) => {
            let out: Vec<Value> = batch.into_iter().filter_map(|m| one(m, shared, &mut NoAsking)).collect();
            (!out.is_empty()).then(|| Value::Array(out).to_string())
        }
        m => one(m, shared, &mut asker).map(|v| v.to_string()),
    };
    if asker.started {
        if let Some(a) = answer {
            http::event(asker.stream, &a)?;
        }
        return Ok(false);
    }
    match answer {
        Some(body) => http::respond(asker.stream, 200, "application/json", body.as_bytes(), &[])?,
        None => http::respond(asker.stream, 202, "application/json", b"", &[])?,
    }
    Ok(true)
}

/// Asks the person something through the agent's client.
trait Ask {
    /// `Some(yes)` once they answered; `None` if this client can't be asked.
    fn ask(&mut self, question: &str) -> Option<bool>;
    fn can(&self) -> bool;
}

struct NoAsking;

impl Ask for NoAsking {
    fn ask(&mut self, _: &str) -> Option<bool> {
        None
    }
    fn can(&self) -> bool {
        false
    }
}

/// Asks over the POST's own answer, turned into a stream of events.
struct Asker<'a> {
    stream: &'a mut TcpStream,
    session: Option<Arc<Session>>,
    started: bool,
}

impl Ask for Asker<'_> {
    fn can(&self) -> bool {
        self.session.is_some()
    }

    fn ask(&mut self, question: &str) -> Option<bool> {
        let session = self.session.clone()?;
        if !self.started {
            http::start_events(self.stream, &[]).ok()?;
            self.started = true;
        }
        let id = json!(format!("lightair-ask-{}", session.next.fetch_add(1, Ordering::Relaxed)));
        let (tx, rx) = crossbeam_channel::bounded(1);
        session.waiting.lock().insert(id.to_string(), tx);
        let request = json!({"jsonrpc": "2.0", "id": id, "method": "elicitation/create", "params": {
            "message": question,
            "requestedSchema": {"type": "object", "properties": {}},
        }});
        if http::event(self.stream, &request.to_string()).is_err() {
            session.waiting.lock().remove(&id.to_string());
            return Some(false);
        }
        let until = Instant::now() + ASK_WITHIN;
        let answer = loop {
            match rx.recv_timeout(KEEP_ALIVE.min(until.saturating_duration_since(Instant::now()))) {
                Ok(a) => break Some(a),
                Err(crossbeam_channel::RecvTimeoutError::Timeout) if Instant::now() < until => {
                    if http::keep_alive(self.stream).is_err() {
                        break None;
                    }
                }
                Err(_) => break None,
            }
        };
        session.waiting.lock().remove(&id.to_string());
        Some(answer.is_some_and(|a| a.pointer("/result/action").and_then(Value::as_str) == Some("accept")))
    }
}

fn one(msg: Value, shared: &Shared, asker: &mut dyn Ask) -> Option<Value> {
    let id = msg.get("id").cloned()?;
    // a response to something we asked (handled before)
    let method = msg.get("method").and_then(Value::as_str)?;
    let params = msg.get("params").cloned().unwrap_or(json!({}));
    let result = match method {
        "initialize" => {
            let asked = params.get("protocolVersion").and_then(Value::as_str).unwrap_or(VERSIONS[0]);
            let version = VERSIONS.iter().find(|v| **v == asked).copied().unwrap_or(VERSIONS[0]);
            Ok(json!({
                "protocolVersion": version,
                "capabilities": {
                    "tools": {"listChanged": false},
                    "resources": {"subscribe": true, "listChanged": false},
                    "prompts": {"listChanged": false},
                },
                "serverInfo": {"name": "lightair", "title": "Lightair", "version": env!("CARGO_PKG_VERSION")},
                "instructions": INSTRUCTIONS,
            }))
        }
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({"tools": tools::list()})),
        "tools/call" => Ok(call(&params, shared, asker)),
        "resources/list" => Ok(json!({"resources": resources::list()})),
        "resources/templates/list" => Ok(json!({"resourceTemplates": []})),
        "resources/read" => resources::read(&params, shared),
        "resources/subscribe" | "resources/unsubscribe" => Err((
            rpc::INVALID_REQUEST,
            "subscriptions need a session: send initialize over HTTP and give its Mcp-Session-Id".into(),
        )),
        "prompts/list" => Ok(json!({"prompts": resources::prompts()})),
        "prompts/get" => resources::prompt(&params),
        "logging/setLevel" => Ok(json!({})),
        "completion/complete" => Ok(json!({"completion": {"values": []}})),
        _ => Err((rpc::NO_METHOD, format!("no method {method}"))),
    };
    Some(match result {
        Ok(r) => json!({"jsonrpc": "2.0", "id": id, "result": r}),
        Err((c, m)) => error(&id, c, &m),
    })
}

/// A tool's call: its method's answer as text (or an image), or the error as a tool error.
fn call(params: &Value, shared: &Shared, asker: &mut dyn Ask) -> Value {
    let name = params.get("name").and_then(Value::as_str).unwrap_or("");
    let mut args = params.get("arguments").cloned().unwrap_or(json!({}));
    if !args.is_object() {
        args = json!({});
    }
    let method = match tools::method_of(name, &mut args) {
        Ok(m) => m,
        Err(e) => return tool_error(&e),
    };
    let confirm = if asker.can() { Confirm::Can } else { Confirm::Cannot };
    let mut reply = shared.call_confirm("MCP", &method, args.clone(), confirm);
    if let Err(e) = &reply
        && e.kind == ErrorKind::Confirm
    {
        reply = match asker.ask(&e.message) {
            Some(true) => shared.call_confirm("MCP", &method, args, Confirm::Given),
            Some(false) => return tool_error("The person said no (or didn't answer), so Lightair didn't do it."),
            None => shared.call_confirm("MCP", &method, args, Confirm::Cannot),
        };
    }
    match reply {
        Ok(result) if method == "scene.thumbnails" => {
            let mut content: Vec<Value> = vec![];
            for t in result.get("thumbnails").and_then(Value::as_array).into_iter().flatten() {
                content.push(json!({"type": "text", "text": format!("Scene {}", t.get("scene").map(Value::to_string).unwrap_or_default())}));
                content
                    .push(json!({"type": "image", "data": t.get("data").and_then(Value::as_str).unwrap_or_default(),
                    "mimeType": t.get("mime").and_then(Value::as_str).unwrap_or("image/jpeg")}));
            }
            json!({"content": content})
        }
        Ok(result) if method == "screenshot" => {
            let data = result.get("data").and_then(Value::as_str).unwrap_or_default();
            let size = format!(
                "Picture, {}×{}",
                result.get("width").and_then(Value::as_u64).unwrap_or(0),
                result.get("height").and_then(Value::as_u64).unwrap_or(0)
            );
            json!({"content": [
                {"type": "image", "data": data, "mimeType": result.get("mime").and_then(Value::as_str).unwrap_or("image/png")},
                {"type": "text", "text": size},
            ]})
        }
        Ok(result) if method == "editor.snapshot" => {
            let data = result.get("png").or_else(|| result.get("data")).and_then(Value::as_str).unwrap_or_default();
            let what = format!(
                "Frame at {} ms, {}×{}",
                result.get("at_ms").and_then(Value::as_f64).unwrap_or(0.0),
                result.get("width").and_then(Value::as_u64).unwrap_or(0),
                result.get("height").and_then(Value::as_u64).unwrap_or(0)
            );
            json!({"content": [
                {"type": "image", "data": data, "mimeType": "image/png"},
                {"type": "text", "text": what},
            ]})
        }
        Ok(result) => {
            let text = serde_json::to_string_pretty(&result).unwrap_or_default();
            let mut out = json!({"content": [{"type": "text", "text": text}]});
            if result.is_object() {
                out["structuredContent"] = result;
            }
            out
        }
        Err(e) => tool_error(&e.message),
    }
}

fn tool_error(message: &str) -> Value {
    json!({"content": [{"type": "text", "text": message}], "isError": true})
}

/// `GET /mcp`: the session's notifications until it goes, another stream replaces this one, or
/// the server stops.
fn listen(stream: &mut TcpStream, shared: &Arc<Shared>, session: &Arc<Session>, peer: &str) -> io::Result<()> {
    let mine = session.stream.fetch_add(1, Ordering::AcqRel) + 1;
    let joined = shared.join("MCP", peer.to_owned());
    http::start_events(stream, &[])?;
    let mut last_stats = Instant::now();
    let mut quiet_since = Instant::now();
    loop {
        if shared.stopping() || session.stream.load(Ordering::Acquire) != mine {
            return Ok(());
        }
        let mut changed: HashSet<&'static str> = HashSet::new();
        if let Ok(first) = joined.events.recv_timeout(Duration::from_millis(500)) {
            changed.extend(resources::touched_by(&first.name));
            // what came with it says the same
            while let Ok(e) = joined.events.try_recv() {
                changed.extend(resources::touched_by(&e.name));
            }
        }
        if joined.resync.swap(false, Ordering::AcqRel) {
            changed.extend(resources::ALL);
        }
        if last_stats.elapsed() >= resources::STATS_EVERY {
            last_stats = Instant::now();
            changed.insert(resources::STATS);
        }
        let subscribed = session.subscribed.lock().clone();
        let mut sent = false;
        for uri in changed.into_iter().filter(|u| subscribed.contains(*u)) {
            let note = json!({"jsonrpc": "2.0", "method": "notifications/resources/updated", "params": {"uri": uri}});
            http::event(stream, &note.to_string())?;
            sent = true;
        }
        if sent {
            quiet_since = Instant::now();
        } else if quiet_since.elapsed() >= KEEP_ALIVE {
            http::keep_alive(stream)?;
            quiet_since = Instant::now();
        }
    }
}

/// `resources/subscribe` and `unsubscribe` within a session (they need one: notifications go to
/// its `GET` stream).
pub(crate) fn subscription(session: &Session, method: &str, params: &Value) -> Result<Value, (i64, String)> {
    let uri = params.get("uri").and_then(Value::as_str).unwrap_or("");
    if !resources::ALL.contains(&uri) {
        return Err((rpc::INVALID_PARAMS, format!("Lightair has no resource {uri}")));
    }
    let mut s = session.subscribed.lock();
    if method == "resources/subscribe" {
        s.insert(uri.to_owned());
    } else {
        s.remove(uri);
    }
    Ok(json!({}))
}

/// Answers what can be answered without Lightair running (`initialize`, the lists, `ping`,
/// prompts); tool calls and reads get an error saying it isn't. For `lightair mcp` while the app
/// is closed.
pub fn answer_without_app(body: &[u8]) -> Option<String> {
    let shared = Shared::new(
        crate::Config { port: 0, lan: false, password: None },
        Arc::new(|_| {
            Err(crate::ApiError::failed("Lightair isn't running (open it, and turn on Settings › Remote API)"))
        }),
    );
    let msg: Value = match serde_json::from_slice(body) {
        Ok(m) => m,
        Err(e) => return Some(error(&Value::Null, rpc::PARSE, &e.to_string()).to_string()),
    };
    match msg {
        Value::Array(batch) => {
            let out: Vec<Value> = batch.into_iter().filter_map(|m| one(m, &shared, &mut NoAsking)).collect();
            (!out.is_empty()).then(|| Value::Array(out).to_string())
        }
        m => one(m, &shared, &mut NoAsking).map(|v| v.to_string()),
    }
}

#[cfg(test)]
pub(crate) use tools::{schemas_parse, tool_names};
