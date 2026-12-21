//! The call's `control` data channel (§6 of the guests protocol): hello and the page's clock,
//! echo cancellation synced both ways, the host's remote controls, and what the page reports
//! (devices, stats, its recording and upload). The pieces of a guest's recording are `upload`'s.

use std::sync::Arc;

use serde_json::{Value, json};

use crate::signal::{self, now_ms};
use crate::Inner;

/// The most bytes in one upload message after its header (the data channel delivers messages of
/// up to 16 KiB, header included).
pub(crate) const MAX_CHUNK: usize = (16 << 10) - 12;

/// Sends `message` on `key`'s guest's control channel, if they're connected.
pub(crate) fn send(inner: &Inner, key: &str, message: &Value) -> bool {
    let state = inner.state.lock();
    match state.invites.iter().find(|i| i.key == key).and_then(|i| i.guest.as_ref()?.peer.as_ref()) {
        Some(p) => {
            p.send_control(message);
            true
        }
        None => false,
    }
}

/// The page's control channel opened: hello, the clock, and what's going on (a recording that
/// runs, the upload's mode).
pub(crate) fn opened(inner: &Arc<Inner>, key: &str, gid: &str) {
    send(inner, key, &json!({"t": "hello", "v": 1, "maxChunk": MAX_CHUNK}));
    ask_clock(inner, key, gid);
    let (recording, mode, on_air) = {
        let state = inner.state.lock();
        let Some(inv) = state.invites.iter().find(|i| i.key == key) else { return };
        (inner.uploads.lock().current(), inv.upload_mode, inv.on_air)
    };
    send(inner, key, &json!({"t": "upload-policy", "mode": mode.label(), "dest": inner.upload_dest()}));
    send(inner, key, &json!({"t": "program", "onAir": on_air}));
    if let Some((rec, kind, at)) = recording {
        send(inner, key, &json!({"t": "record", "on": true, "rec": rec, "kind": kind, "at": at}));
        crate::storage::send_urls(inner, key, &rec, 0);
    }
}

/// Asks the page for its clock (answered with its own time; §6.1).
pub(crate) fn ask_clock(inner: &Inner, key: &str, gid: &str) {
    let mut state = inner.state.lock();
    let Some(s) = signal::session_mut(&mut state, key, gid) else { return };
    let id = s.clock_asked.last().map_or(1, |(id, _)| id + 1);
    let mac = now_ms();
    s.clock_asked.push((id, mac));
    if s.clock_asked.len() > 4 {
        s.clock_asked.remove(0);
    }
    drop(state);
    send(inner, key, &json!({"t": "time", "id": id, "mac": mac}));
}

/// Every few seconds (the server's housekeeping): the clock asked again.
pub(crate) fn tick(inner: &Inner) {
    let due: Vec<(String, String)> = {
        let state = inner.state.lock();
        let now = now_ms();
        state
            .invites
            .iter()
            .filter_map(|i| {
                let g = i.guest.as_ref()?;
                let s = g.proto.as_ref()?;
                let live = g.peer.as_ref()?.state.connected.load(std::sync::atomic::Ordering::Relaxed);
                let due = s
                    .clock_asked
                    .last()
                    .is_none_or(|(_, at)| now.saturating_sub(*at) >= signal::CLOCK_EVERY.as_millis() as u64);
                (live && due).then(|| (i.key.clone(), s.gid.clone()))
            })
            .collect()
    };
    for (key, gid) in due {
        ask_clock(inner, &key, &gid);
    }
}

fn opt_bool(v: &Value) -> Option<bool> {
    v.as_bool()
}

/// A message from the page on the control channel.
pub(crate) fn on_control(inner: &Arc<Inner>, key: &str, gid: &str, v: &Value) {
    let t = v["t"].as_str().unwrap_or("");
    match t {
        "piece" | "index" | "rec-track" | "more-urls" => {
            crate::upload::on_control(inner, key, gid, v);
            return;
        }
        _ => {}
    }
    let mut state = inner.state.lock();
    let Some(inv) = state.invites.iter_mut().find(|i| i.key == key) else { return };
    let echo = &mut inv.echo;
    let Some(s) = inv.guest.as_mut().and_then(|g| g.proto.as_mut()).filter(|s| s.gid == gid) else { return };
    let page = &mut s.page;
    let changed = match t {
        "hello" => {
            page.caps = bounded(&v["caps"]);
            page.devices = bounded(&v["devices"]);
            if let Some(b) = v["device"]["browser"].as_str() {
                page.browser = crate::clean_name(b);
            }
            if let Some(o) = v["device"]["os"].as_str() {
                page.os = crate::clean_name(o);
            }
            page.mobile = v["device"]["mobile"].as_bool().unwrap_or(page.mobile);
            if v["echo"].is_object() {
                echo.merge(&v["echo"]);
            }
            true
        }
        "time" => {
            let now = now_ms();
            if let (Some(id), Some(mac), Some(page_ms)) = (v["id"].as_u64(), v["mac"].as_u64(), v["page"].as_f64())
                && s.clock_asked.contains(&(id, mac))
                && now >= mac
            {
                let rtt = now - mac;
                // the page's time when it answered, against this computer's halfway through
                let offset = page_ms as i64 - (mac + rtt / 2) as i64;
                if s.clock.is_none_or(|(_, best)| rtt <= best) {
                    s.clock = Some((offset, rtt));
                    inner.uploads.lock().clocks.insert(key.to_string(), offset);
                }
            }
            false
        }
        "echo" => echo.merge(v),
        "devices" => {
            page.devices = bounded(v);
            true
        }
        "state" => {
            let before = (page.mic, page.camera);
            page.mic = opt_bool(&v["mic"]).or(page.mic);
            page.camera = opt_bool(&v["camera"]).or(page.camera);
            let e = v["echo"].is_object() && echo.merge(&v["echo"]);
            e || before != (page.mic, page.camera)
        }
        "stats" => {
            let before = page.clone();
            page.cpu = v["cpu"].as_str().filter(|c| c.len() <= 16).map(str::to_string);
            page.battery =
                v["battery"]["level"].as_f64().map(|l| (l.clamp(0.0, 1.0) as f32, v["battery"]["charging"] == true));
            page.network = v["net"]["type"].as_str().filter(|c| c.len() <= 16).map(str::to_string);
            page.too_loud = v["tooLoud"] == true;
            page.hidden = v["hidden"] == true;
            page.send_kbps = v["out"]["sendKbps"].as_f64().map(|k| k.clamp(0.0, 1e6) as u32);
            page.available_kbps = v["out"]["availableKbps"].as_f64().map(|k| k.clamp(0.0, 1e6) as u32);
            page.limited_by = v["out"]["qualityLimitationReason"].as_str().filter(|c| c.len() <= 16).map(str::to_string);
            // a redraw only when something shown changed
            before.cpu != page.cpu
                || before.too_loud != page.too_loud
                || before.network != page.network
                || before.limited_by != page.limited_by
                || before.battery.map(|b| ((b.0 * 20.0) as u32, b.1)) != page.battery.map(|b| ((b.0 * 20.0) as u32, b.1))
        }
        // left the show with pieces still to send: the connection stays for the upload
        "leave" => {
            page.left_show = true;
            true
        }
        "rec-state" => {
            page.recording = bounded(v);
            true
        }
        "upload" => {
            let was = page.upload.clone();
            page.upload = bounded(v);
            was["state"] != page.upload["state"] || was["here"] != page.upload["here"]
        }
        _ => {
            tracing::debug!(t, "guests: an unknown control message");
            false
        }
    };
    drop(state);
    if changed {
        inner.sink.changed(key);
    }
}

/// A page's JSON kept only if it's small (what it reports is shown, never trusted as a path).
fn bounded(v: &Value) -> Value {
    if v.to_string().len() <= 8 << 10 { v.clone() } else { Value::Null }
}

/// Sends the echo switch's state after the host changed it.
pub(crate) fn send_echo(inner: &Inner, key: &str) {
    let echo = {
        let state = inner.state.lock();
        let Some(inv) = state.invites.iter().find(|i| i.key == key) else { return };
        inv.echo
    };
    send(inner, key, &json!({"t": "echo", "on": echo.on, "by": "host", "seq": echo.seq}));
}
