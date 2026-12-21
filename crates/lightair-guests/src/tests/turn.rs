//! The relay's per-call logins as its key API answers them.

use serde_json::json;

use super::*;

#[test]
fn the_relays_logins_leave_out_port_53_and_keep_the_credentials() {
    // as Cloudflare Realtime TURN's generate-ice-servers answers: browsers refuse port 53
    let answer = json!({"iceServers": [
        {"urls": ["stun:stun.cloudflare.com:3478", "stun:stun.cloudflare.com:53"]},
        {"urls": [
            "turn:turn.cloudflare.com:3478?transport=udp",
            "turn:turn.cloudflare.com:53?transport=udp",
            "turn:turn.cloudflare.com:3478?transport=tcp",
            "turn:turn.cloudflare.com:80?transport=tcp",
            "turns:turn.cloudflare.com:5349?transport=tcp",
            "turns:turn.cloudflare.com:443?transport=tcp"
         ],
         "username": "user-for-this-call",
         "credential": "secret-for-this-call"}
    ]});
    let servers = parse(&answer);
    let urls: Vec<&str> = servers.iter().flat_map(|s| s.urls.iter().map(String::as_str)).collect();
    assert!(!urls.iter().any(|u| u.split('?').next().unwrap().ends_with(":53")), "{urls:?}");
    assert!(urls.contains(&"turn:turn.cloudflare.com:3478?transport=udp"), "{urls:?}");
    let relay = servers.iter().find(|s| s.urls.iter().any(|u| u.starts_with("turn"))).unwrap();
    assert_eq!(relay.username.as_deref(), Some("user-for-this-call"));
    assert_eq!(relay.credential.as_deref(), Some("secret-for-this-call"));
}

#[test]
fn a_single_server_object_is_read_too() {
    let answer = json!({"iceServers": {"urls": "turn:relay.example.com:3478", "username": "u", "credential": "c"}});
    let servers = parse(&answer);
    assert_eq!(servers.len(), 1);
    assert_eq!(servers[0].urls, ["turn:relay.example.com:3478"]);
}

#[test]
fn addresses_that_arent_ice_servers_are_left_out() {
    let answer = json!({"iceServers": [{"urls": ["https://example.com/", "javascript:alert(1)"]}]});
    assert!(parse(&answer).is_empty());
}
