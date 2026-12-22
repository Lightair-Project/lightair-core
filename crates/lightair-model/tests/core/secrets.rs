//! What's taken out of settings before they're written where others may see them: whatever is named
//! as a secret, and all of an address but where it goes.

use lightair_model::secrets::{clean, clean_effect, file_name, name, text};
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

#[test]
fn a_name_is_as_written_but_for_an_address_or_a_value_named_as_a_secret() {
    for ordinary in [
        "Q&A: Maya / Sam = 16:9",
        "Cam 1/2 (wide), 50% = half?",
        "Token of thanks",
        "The author's key=C minor",
        "example.com/shop",
        "Maya @ home",
        "",
    ] {
        assert_eq!(name(ordinary), ordinary);
    }
    for (written, kept) in [
        ("Alerts (https://a.example.com/box/T0KEN?x=1)", "Alerts (https://a.example.com)"),
        ("a.example.com/box?token=T0KEN", "a.example.com"),
        ("a.example.com/alert-box/v3/AB12CD34EF56GH78", "a.example.com"),
        ("maya:pw@example.com/feed", "example.com"),
        ("Goal token=T0KEN", "Goal token="),
        ("id=7&api_key=T0KEN&size=2", "id=7&api_key=&size=2"),
    ] {
        assert_eq!(name(written), kept, "{written}");
    }
    assert_eq!(file_name("box token=T0KEN.png"), "box token=.png", "its extension stays");
}
