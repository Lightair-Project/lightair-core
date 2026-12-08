use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::Arc;

use parking_lot::Mutex;
use serde_json::{Value, json};
use tungstenite::Message;

use crate::{ApiError, Call, Config, Handler, Server};

type Calls = Arc<Mutex<Vec<(String, Value)>>>;

/// A Lightair with one scene, answering a few methods and noting every call.
fn server(password: Option<&str>) -> (Server, Calls) {
    let calls = Arc::new(Mutex::new(vec![]));
    let seen = calls.clone();
    let handler: Handler = Arc::new(move |c: Call| {
        seen.lock().push((c.method.clone(), c.params.clone()));
        match c.method.as_str() {
            "state.get" => Ok(json!({
                "program": {"id": "s1", "name": "Main"},
                "scenes": [{"id": "s1", "name": "Main", "objects": [
                    {"id": "o1", "name": "Cam", "source": "src1", "parent": null, "visible": true, "locked": false, "x": 0, "y": 0, "width": 1920, "height": 1080}
                ]}, {"id": "s2", "name": "BRB", "objects": []}],
                "sources": [{"id": "src1", "name": "Cam", "kind": "lightair_camera"}],
                "tracks": [{"id": "t1", "name": "Cam", "source": "src1", "volume_db": -6.0, "muted": false}],
                "canvases": [{"id": "c1", "name": "Landscape", "width": 1920, "height": 1080}],
                "outputs": {
                    "recording": {"active": false, "paused": false},
                    "streaming": {"active": true, "destinations": [
                        {"id": "d1", "name": "Twitch", "canvas": "c1", "active": true, "state": "active", "seconds": 12.0, "bytes": 4000, "total_frames": 700, "dropped": {"network": 2, "encoder": 1}},
                        {"id": "d2", "name": "YouTube", "canvas": "c1", "active": false, "state": "idle", "seconds": 0.0},
                    ]},
                },
            })),
            "app.version" => Ok(json!({"version": "0.1.0", "workspace": "Test"})),
            "source.get" => Ok(json!({"id": "src2", "name": "Title", "kind": "text_ft2_source_v2", "settings": {
                "text": "Hi", "color1": "#336699", "color2": "#33669980", "font": {"size": 64}
            }})),
            "screenshot" => Ok(json!({"mime": "image/png", "data": "iVBORw0KGgo=", "width": 2, "height": 2})),
            "record.start" | "scene.switch" | "object.update" | "audio.set" | "output.start" | "output.stop" => {
                Ok(json!({}))
            }
            _ => Err(ApiError::new(crate::ErrorKind::Unknown, "no such method")),
        }
    });
    let config = Config { port: 0, lan: false, password: password.map(str::to_owned) };
    (Server::start(config, handler).unwrap(), calls)
}

fn post(port: u16, path: &str, body: &str, auth: Option<&str>) -> (u16, String) {
    let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    let auth = auth.map(|a| format!("Authorization: Bearer {a}\r\n")).unwrap_or_default();
    write!(s, "POST {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\n{auth}Content-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).unwrap();
    let status = out[9..12].parse().unwrap();
    (status, out.split_once("\r\n\r\n").map(|(_, b)| b.to_string()).unwrap_or_default())
}

fn mcp(port: u16, body: &str) -> Value {
    let (status, body) = post(port, "/mcp", body, Some("pw"));
    assert_eq!(status, 200, "{body}");
    serde_json::from_str(&body).unwrap()
}

#[test]
fn mcp_asks_for_the_password() {
    let (srv, calls) = server(Some("pw"));
    let port = srv.addr().port();
    let init = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}"#;
    assert_eq!(post(port, "/mcp", init, None).0, 401);
    assert_eq!(post(port, "/mcp", init, Some("wrong")).0, 401);
    let call = r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"recording","arguments":{"action":"start"}}}"#;
    assert_eq!(post(port, "/mcp", call, None).0, 401);
    assert!(calls.lock().is_empty(), "nothing reached the app");
    assert_eq!(mcp(port, init)["result"]["protocolVersion"], "2025-06-18");
    let (status, _) = post(port, "/mcp", r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#, Some("pw"));
    assert_eq!(status, 202);
}

#[test]
fn mcp_lists_every_tool_with_a_schema_that_parses() {
    let (srv, _) = server(Some("pw"));
    let v = mcp(srv.addr().port(), r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#);
    assert_eq!(v["result"]["tools"].as_array().unwrap().len(), crate::mcp::tool_names().len());
    assert!(crate::mcp::schemas_parse());
}

#[test]
fn mcp_tools_call_the_app_and_its_errors_are_the_tools() {
    let (srv, calls) = server(Some("pw"));
    let port = srv.addr().port();
    let call = |name: &str, args: &str| {
        mcp(
            port,
            &format!(
                r#"{{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{{"name":"{name}","arguments":{args}}}}}"#
            ),
        )
    };
    let v = call("recording", r#"{"action":"start"}"#);
    assert!(v["result"]["isError"].is_null(), "{v}");
    assert_eq!(calls.lock().last().unwrap().0, "record.start");
    assert_eq!(call("screenshot", "{}")["result"]["content"][0]["type"], "image");
    assert_eq!(call("get_stats", "{}")["result"]["isError"], true, "the method's error is the tool's");
}

#[test]
fn other_hosts_are_refused() {
    let (srv, _) = server(None);
    let port = srv.addr().port();
    let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    write!(s, "GET / HTTP/1.1\r\nHost: evil.example:4455\r\n\r\n").unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).unwrap();
    assert!(out.starts_with("HTTP/1.1 403"), "{out}");
}

fn read_json(ws: &mut tungstenite::WebSocket<tungstenite::stream::MaybeTlsStream<TcpStream>>) -> Value {
    loop {
        if let Message::Text(t) = ws.read().unwrap() {
            return serde_json::from_str(t.as_str()).unwrap();
        }
    }
}

type Ws = tungstenite::WebSocket<tungstenite::stream::MaybeTlsStream<TcpStream>>;

fn connect(url: &str) -> Ws {
    let mut req = tungstenite::client::IntoClientRequest::into_client_request(url).unwrap();
    if url.ends_with('/') {
        req.headers_mut().insert("Sec-WebSocket-Protocol", "obswebsocket.json".parse().unwrap());
    }
    let stream = TcpStream::connect(req.uri().authority().unwrap().as_str()).unwrap();
    let (ws, _) = tungstenite::client(req, tungstenite::stream::MaybeTlsStream::Plain(stream)).unwrap();
    ws
}

#[test]
fn obs_websocket_identifies_and_answers() {
    let (srv, calls) = server(Some("secret"));
    let mut ws = connect(&format!("ws://127.0.0.1:{}/", srv.addr().port()));
    let hello = read_json(&mut ws);
    assert_eq!(hello["op"], 0);
    let a = &hello["d"]["authentication"];
    let auth = crate::obs::auth_string("secret", a["salt"].as_str().unwrap(), a["challenge"].as_str().unwrap());
    ws.send(Message::text(json!({"op": 1, "d": {"rpcVersion": 1, "authentication": auth}}).to_string())).unwrap();
    assert_eq!(read_json(&mut ws)["op"], 2);

    ws.send(Message::text(json!({"op": 6, "d": {"requestType": "GetSceneList", "requestId": "a"}}).to_string()))
        .unwrap();
    let r = read_json(&mut ws);
    assert_eq!(r["d"]["requestStatus"]["code"], 100);
    assert_eq!(r["d"]["responseData"]["currentProgramSceneName"], "Main");
    // bottom first
    assert_eq!(r["d"]["responseData"]["scenes"][0]["sceneName"], "BRB");

    ws.send(Message::text(json!({"op": 6, "d": {"requestType": "SetInputMute", "requestId": "b", "requestData": {"inputName": "Cam", "inputMuted": true}}}).to_string())).unwrap();
    assert_eq!(read_json(&mut ws)["d"]["requestStatus"]["result"], true);
    assert_eq!(calls.lock().last().unwrap(), &("audio.set".to_string(), json!({"track": "t1", "muted": true})));

    let id = crate::obs::item_id("o1");
    ws.send(Message::text(json!({"op": 8, "d": {"requestId": "c", "requests": [
        {"requestType": "SetSceneItemEnabled", "requestData": {"sceneName": "Main", "sceneItemId": id, "sceneItemEnabled": false}},
        {"requestType": "Nope"},
    ]}}).to_string())).unwrap();
    let b = read_json(&mut ws);
    assert_eq!(b["op"], 9);
    assert_eq!(b["d"]["results"][0]["requestStatus"]["result"], true);
    assert_eq!(b["d"]["results"][1]["requestStatus"]["code"], 204);

    srv.emit("scene.program", json!({"id": "s2", "name": "BRB"}));
    let e = read_json(&mut ws);
    assert_eq!(e["d"]["eventType"], "CurrentProgramSceneChanged");
    assert_eq!(e["d"]["eventData"]["sceneName"], "BRB");
}

#[test]
fn obs_websocket_has_each_destination_as_an_output() {
    let (srv, calls) = server(None);
    let mut ws = connect(&format!("ws://127.0.0.1:{}/", srv.addr().port()));
    read_json(&mut ws);
    ws.send(Message::text(json!({"op": 1, "d": {"rpcVersion": 1}}).to_string())).unwrap();
    assert_eq!(read_json(&mut ws)["op"], 2);
    let mut ask = |kind: &str, data: Value| {
        ws.send(Message::text(
            json!({"op": 6, "d": {"requestType": kind, "requestId": "x", "requestData": data}}).to_string(),
        ))
        .unwrap();
        read_json(&mut ws)["d"].clone()
    };
    let list = ask("GetOutputList", json!({}));
    assert_eq!(list["responseData"]["outputs"][0]["outputName"], "Twitch");
    assert_eq!(list["responseData"]["outputs"][0]["outputWidth"], 1920);
    assert_eq!(list["responseData"]["outputs"][1]["outputActive"], false);
    let status = ask("GetOutputStatus", json!({"outputName": "Twitch"}));
    assert_eq!(status["responseData"]["outputActive"], true);
    assert_eq!(status["responseData"]["outputSkippedFrames"], 1, "the encoder's");
    assert_eq!(status["responseData"]["outputTotalFrames"], 700);
    assert_eq!(ask("GetOutputStatus", json!({"outputName": "Nope"}))["requestStatus"]["code"], 600);
    // start one that's idle; refuse starting one that's live
    assert_eq!(ask("StartOutput", json!({"outputName": "YouTube"}))["requestStatus"]["result"], true);
    assert_eq!(calls.lock().last().unwrap(), &("output.start".to_string(), json!({"output": "d2"})));
    assert_eq!(ask("StartOutput", json!({"outputName": "Twitch"}))["requestStatus"]["code"], 500);
    assert_eq!(ask("StopOutput", json!({"outputName": "YouTube"}))["requestStatus"]["code"], 501);
    assert_eq!(ask("ToggleOutput", json!({"outputName": "Twitch"}))["responseData"]["outputActive"], false);
    assert_eq!(calls.lock().last().unwrap(), &("output.stop".to_string(), json!({"output": "d1"})));
}

#[test]
fn obs_websocket_gives_a_sources_colours_as_obs_numbers() {
    let (srv, _) = server(None);
    let mut ws = connect(&format!("ws://127.0.0.1:{}/", srv.addr().port()));
    read_json(&mut ws);
    ws.send(Message::text(json!({"op": 1, "d": {"rpcVersion": 1}}).to_string())).unwrap();
    assert_eq!(read_json(&mut ws)["op"], 2);
    ws.send(Message::text(json!({"op": 6, "d": {"requestType": "GetInputSettings", "requestId": "x", "requestData": {"inputName": "Title"}}}).to_string())).unwrap();
    let r = read_json(&mut ws);
    // 0xAABBGGRR, as OBS sends them; the rest as it is
    assert_eq!(
        r["d"]["responseData"]["inputSettings"],
        json!({"text": "Hi", "color1": 0xFF996633u32, "color2": 0x80996633u32, "font": {"size": 64}}),
        "{r}"
    );
}

#[test]
fn obs_websocket_refuses_a_wrong_password() {
    let (srv, _) = server(Some("secret"));
    let mut ws = connect(&format!("ws://127.0.0.1:{}/", srv.addr().port()));
    let _hello = read_json(&mut ws);
    ws.send(Message::text(json!({"op": 1, "d": {"rpcVersion": 1, "authentication": "nope"}}).to_string())).unwrap();
    match ws.read() {
        Ok(Message::Close(Some(f))) => assert_eq!(u16::from(f.code), 4009),
        other => panic!("expected a close, got {other:?}"),
    }
}

#[test]
fn json_rpc_needs_the_password_then_answers() {
    let (srv, _) = server(Some("pw"));
    let mut ws = connect(&format!("ws://127.0.0.1:{}/rpc", srv.addr().port()));
    ws.send(Message::text(r#"{"jsonrpc":"2.0","id":1,"method":"state.get"}"#)).unwrap();
    assert_eq!(read_json(&mut ws)["error"]["code"], -32001);
    ws.send(Message::text(r#"{"jsonrpc":"2.0","id":2,"method":"auth.login","params":{"password":"pw"}}"#)).unwrap();
    assert_eq!(read_json(&mut ws)["result"]["authenticated"], true);
    ws.send(Message::text(
        r#"[{"jsonrpc":"2.0","id":3,"method":"app.version"},{"jsonrpc":"2.0","id":4,"method":"nope"}]"#,
    ))
    .unwrap();
    let b = read_json(&mut ws);
    assert_eq!(b[0]["result"]["workspace"], "Test");
    assert_eq!(b[1]["error"]["code"], -32601);
    srv.emit("record.state", json!({"active": true}));
    let e = read_json(&mut ws);
    assert_eq!(e["method"], "event");
    assert_eq!(e["params"]["name"], "record.state");
}

#[test]
fn stopping_disconnects() {
    let (srv, _) = server(None);
    let port = srv.addr().port();
    let mut ws = connect(&format!("ws://127.0.0.1:{port}/rpc"));
    drop(srv);
    let closed = (0..50).any(|_| matches!(ws.read(), Ok(Message::Close(_)) | Err(_)));
    assert!(closed, "an open session is closed");
    // and nothing new is served: refused, or met with silence
    if let Ok(mut s) = TcpStream::connect(("127.0.0.1", port)) {
        let _ = write!(s, "GET / HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n");
        let mut out = String::new();
        let _ = s.read_to_string(&mut out);
        assert!(!out.starts_with("HTTP/1.1 200"), "{out}");
    }
}

#[test]
fn a_stalled_client_drops_meters_and_is_told_to_resync() {
    let handler: Handler = Arc::new(|_c: Call| Ok(serde_json::json!({})));
    let server = Server::start(Config { port: 0, lan: false, password: None }, handler).unwrap();
    // a client that reads nothing
    let joined = server.shared.join("test", "nowhere".into());
    for _ in 0..crate::QUEUE + 50 {
        server.emit("audio.levels", serde_json::json!({}));
    }
    assert_eq!(joined.events.len(), crate::QUEUE, "the queue is bounded");
    assert!(!joined.resync.load(std::sync::atomic::Ordering::Acquire), "meters dropped quietly");
    server.emit("scene.program", serde_json::json!({"id": "s2"}));
    assert!(joined.resync.load(std::sync::atomic::Ordering::Acquire), "a lost scene change means a resync");
}
