//! What's taken out of settings before they're written where others may see them: whatever is named
//! as a secret, and all of an address but where it goes.

use lightair_model::secrets::{clean, clean_effect, text};
use serde_json::json;

#[test]
fn an_address_keeps_only_its_scheme_and_host() {
    for (address, kept) in [
        ("https://user:pass@alerts.example.com:8443/box/T0KEN?t=T0KEN#T0KEN", "https://alerts.example.com:8443"),
        ("wss://example.com?T0KEN", "wss://example.com"),
        ("https://example.com\\T0KEN", "https://example.com"),
        ("rtmps://live.example.com/app/T0KEN with spaces", "rtmps://live.example.com with spaces"),
        ("see https://a.example/T0KEN, (http://b.example/T0KEN)", "see https://a.example (http://b.example)"),
        ("a{b:url('https://c.example/T0KEN')} d{e:url(//f)}", "a{b:url('https://c.example')} d{e:url(//f)}"),
        ("no address: 16:9, a//b", "no address: 16:9, a//b"),
    ] {
        assert_eq!(text(address), kept, "{address}");
    }
}

#[test]
fn a_sources_secrets_are_emptied_however_deep_and_the_rest_is_as_it_was() {
    let mut s = json!({"width": 800, "author": "Maya", "key": "k", "API-Key": "a", "pin": {"accessToken": 1234},
                       "list": [{"stream_key": "s", "url": "https://example.com/T"}], "Authorization": "Bearer b"});
    clean(&mut s);
    assert_eq!(
        s,
        json!({"width": 800, "author": "Maya", "key": "", "API-Key": "", "pin": {"accessToken": ""},
               "list": [{"stream_key": "", "url": "https://example.com"}], "Authorization": ""})
    );
}

#[test]
fn an_effects_key_is_its_note_or_colour_not_a_secret() {
    let mut s = json!({"key": 7, "token": "t"});
    clean_effect(&mut s);
    assert_eq!(s, json!({"key": 7, "token": ""}));
}
