//! Made-up events to try a widget or an automation with (the Inspector's and Activity panel's
//! test buttons), and the samples a widget's placeholder shows. They carry `test`, so session
//! totals and automations that skip tests leave them out.

use std::sync::atomic::{AtomicU64, Ordering};

use lightair_live::event::text_fragments;
use lightair_live::{ChatEvent, Fragment, Kind, Paid, Role, User};

pub const KINDS: &[(&str, &str)] = &[
    ("follow", "Follow"),
    ("sub", "Subscription"),
    ("paid", "Donation"),
    ("cheer", "Cheer"),
    ("raid", "Raid"),
    ("message", "Chat message"),
];

const ALERTS: &[(&str, &str)] =
    &[("follow", "Follow"), ("sub", "Subscription"), ("paid", "Donation"), ("cheer", "Cheer"), ("raid", "Raid")];
const CHAT: &[(&str, &str)] = &[
    ("message", "Chat message"),
    ("emotes", "Message with emotes"),
    ("follow", "Follow"),
    ("sub", "Subscription"),
    ("paid", "Donation"),
    ("cheer", "Cheer"),
    ("raid", "Raid"),
];

/// The tests a widget of `kind` reacts to, as (kind, name): what its Inspector offers. An
/// imported widget's could use any; one that never looks at events gets none.
pub fn for_widget(kind: &str) -> &'static [(&'static str, &'static str)] {
    match kind {
        "alert-box" | "event-list" | "credits" => ALERTS,
        // a raid adds no time
        "subathon" => &ALERTS[..4],
        "chat-box" | "custom" => CHAT,
        "emote-wall" | "emote-combo" => &CHAT[1..2],
        "poll" => &[("vote", "A vote")],
        _ => &[],
    }
}

/// What a widget of `kind` shows while its placeholder is on (the events it would get): one of
/// each test it reacts to, a few chat lines for a chat box, a message for the featured message,
/// alerts for a label (its latest follow, sub…).
/// Widgets that show live data rather than events make up their own.
pub fn samples(kind: &str, platform: &str) -> Vec<ChatEvent> {
    let mut kinds: Vec<&str> = for_widget(kind).iter().map(|(k, _)| *k).filter(|k| *k != "vote").collect();
    match kind {
        "chat-box" => drop(kinds.splice(1..1, ["message", "message"])),
        "featured" => kinds.push("message"),
        "label" => kinds = ALERTS.iter().map(|(k, _)| *k).collect(),
        _ => {}
    }
    kinds.into_iter().map(|k| make(k, platform)).collect()
}

/// Emotes drawn here (no platform's), for test messages: (code, picture).
const EMOTES: &[(&str, &str)] = &[
    (
        "laHype",
        "data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 64 64'%3E%3Ccircle cx='32' cy='32' r='30' fill='%23FFC93C'/%3E%3Ccircle cx='22' cy='26' r='5' fill='%23332'/%3E%3Ccircle cx='42' cy='26' r='5' fill='%23332'/%3E%3Cpath d='M16 38q16 18 32 0z' fill='%23332'/%3E%3C/svg%3E",
    ),
    (
        "laLove",
        "data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 64 64'%3E%3Cpath d='M32 56 8 32a13 13 0 0 1 24-17 13 13 0 0 1 24 17z' fill='%23FF4A6E'/%3E%3C/svg%3E",
    ),
    (
        "laWow",
        "data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 64 64'%3E%3Ccircle cx='32' cy='32' r='30' fill='%237AD7FF'/%3E%3Ccircle cx='22' cy='25' r='6' fill='%23fff'/%3E%3Ccircle cx='42' cy='25' r='6' fill='%23fff'/%3E%3Ccircle cx='22' cy='25' r='3' fill='%23223'/%3E%3Ccircle cx='42' cy='25' r='3' fill='%23223'/%3E%3Cellipse cx='32' cy='45' rx='7' ry='9' fill='%23223'/%3E%3C/svg%3E",
    ),
];

fn emote(i: usize) -> Fragment {
    let (code, image) = EMOTES[i % EMOTES.len()];
    Fragment::Emote { provider: "lightair".into(), id: code.into(), code: code.into(), image: image.into() }
}

/// Where test events' own ids start (far above any the hub gives).
const TEST_IDS: u64 = 1 << 62;

const NAMES: &[&str] = &["NightOwl", "pixel_pat", "Mochi", "TurboTaco", "Sora", "lumen", "Kitsune", "Bramble"];
const LINES: &[&str] = &[
    "Love the stream!",
    "Hello from Jakarta 👋",
    "That play was clean",
    "GG everyone",
    "First time here, this is great",
];

/// A test event of `kind` ("follow", "sub", "paid", "cheer", "raid", "message", "emotes": a
/// message with emotes, the first always the same so a combo builds; "vote": "1" or "2" in chat)
/// on `platform`.
pub fn make(kind: &str, platform: &str) -> ChatEvent {
    static N: AtomicU64 = AtomicU64::new(0);
    let n = N.fetch_add(1, Ordering::Relaxed) as usize;
    let name = NAMES[n % NAMES.len()];
    let line = LINES[n % LINES.len()];
    let (k, paid, headline, text) = match kind {
        "follow" => (Kind::Follow, None, None, ""),
        "sub" => (Kind::Membership, None, Some(format!("{name} subscribed for {} months", 1 + n % 12)), line),
        "paid" => {
            let amount = [5.0, 10.0, 25.0, 50.0][n % 4];
            (Kind::Paid, Some(Paid { display: format!("${amount:.2}"), amount, currency: "USD".into() }), None, line)
        }
        "cheer" => {
            let amount = [100.0, 500.0, 1000.0][n % 3];
            (Kind::Paid, Some(Paid { display: format!("{amount} bits"), amount, currency: "BITS".into() }), None, line)
        }
        "raid" => (Kind::Raid { viewers: [12, 48, 230][n % 3] }, None, None, ""),
        _ => (Kind::Message, None, None, line),
    };
    let fragments = match kind {
        "emotes" => vec![emote(0), Fragment::Text { text: " ".into() }, emote(1 + n % 2)],
        "vote" => text_fragments(&(1 + n % 2).to_string()),
        _ => text_fragments(text),
    };
    let mut e = ChatEvent::new(platform, "test", k).with_fragments(fragments);
    e.user = Some(User {
        id: format!("test-{n}"),
        login: name.to_lowercase(),
        display_name: name.into(),
        color: Some(["#FF7A59", "#59C3FF", "#B57BFF", "#5BE38A"][n % 4].into()),
        roles: if n.is_multiple_of(3) { vec![Role::Subscriber] } else { Vec::new() },
        badges: Vec::new(),
    });
    e.paid = paid;
    e.headline = headline;
    e.native_id = Some(format!("test-{n}"));
    // an id of its own (the hub gives one of its own to those it carries; tests for one widget
    // and samples keep this, so whatever tells events apart by id can)
    e.id = TEST_IDS + n as u64;
    e.test = true;
    e
}
