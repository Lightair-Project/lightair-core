//! What's secret in settings, and taking it out of what's written where others may see it: a raw
//! recording's files (every one of them), a workspace exported to share. One rule for all of
//! them:
//!
//! - A setting named as a secret ([`named`]: a token, a password, a key…) is emptied.
//! - An address keeps where it goes and nothing else ([`place`]): a path as well as a query can hold
//!   a token (an alert box's link does). What needs the whole address reads it from the source in
//!   the workspace, by its id.

use serde_json::Value;

/// Whether a setting called `name` holds a secret.
pub fn named(name: &str) -> bool {
    named_surely(name) || name.trim().eq_ignore_ascii_case("key")
}

/// [`named`], but for a plain "key", which is a musical key or a colour's in an effect's settings.
fn named_surely(name: &str) -> bool {
    let n: String = name.chars().filter(|c| c.is_ascii_alphanumeric()).collect::<String>().to_ascii_lowercase();
    const WORDS: [&str; 12] = [
        "token",
        "secret",
        "password",
        "passwd",
        "passphrase",
        "apikey",
        "streamkey",
        "jwt",
        "oauth",
        "cookie",
        "bearer",
        "credential",
    ];
    WORDS.iter().any(|w| n.contains(w)) || (n.contains("auth") && !n.contains("author")) || n.contains("authoriz")
}

/// Where the address `url` goes: its scheme and host (a file's: its path), without who signs in, its
/// path, query and fragment.
pub fn place(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else { return url.to_string() };
    if scheme.eq_ignore_ascii_case("file") {
        return format!("{scheme}://{}", rest.split(['?', '#']).next().unwrap_or(""));
    }
    let host = rest.split(['/', '?', '#', '\\']).next().unwrap_or("");
    format!("{scheme}://{}", host.rsplit('@').next().unwrap_or(host))
}

/// The addresses in `text`, as their start and end in it.
fn addresses(text: &str) -> Vec<(usize, usize)> {
    let scheme = |c: char| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.');
    let ends = |c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '`' | '<' | '>' | ')' | '(');
    let mut out: Vec<(usize, usize)> = Vec::new();
    for (at, _) in text.match_indices("://") {
        let before = &text[..at];
        let from = before.char_indices().rev().take_while(|(_, c)| scheme(*c)).last().map_or(at, |(i, _)| i);
        if from == at || out.last().is_some_and(|l| from < l.1) {
            continue;
        }
        // (a setting that's an address and nothing else is one to its end)
        let alone = from == 0 && !text.contains(char::is_whitespace);
        let end = if alone { text.len() } else { text[at + 3..].find(ends).map_or(text.len(), |e| at + 3 + e) };
        out.push((from, end));
    }
    out
}

/// `text` with each address in it as `of` gives it (`None`: as it is).
pub fn each_address(text: &str, of: impl Fn(&str) -> Option<String>) -> String {
    let (mut out, mut from) = (String::with_capacity(text.len()), 0);
    for (a, b) in addresses(text) {
        if let Some(new) = of(&text[a..b]) {
            out.push_str(&text[from..a]);
            out.push_str(&new);
            from = b;
        }
    }
    out.push_str(&text[from..]);
    out
}

/// `text` with the addresses in it kept only as where they go ([`place`]).
pub fn text(text: &str) -> String {
    if text.contains("://") { each_address(text, |u| Some(place(u))) } else { text.to_string() }
}

/// A name someone gave (a scene's, a strip's, a guest's, a file's) as it's kept: exactly as they wrote
/// it, but for an address in it, kept as where it goes, one without its scheme when it holds a
/// secret (`example.com/box?token=…`), and a value named as one (`token=…`).
pub fn name(name: &str) -> String {
    let name = text(name);
    if !name.contains(['/', '?', '=']) {
        return name;
    }
    let ends = |c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '`' | '<' | '>' | ')' | '(' | ',' | ';');
    let mut out = String::with_capacity(name.len());
    for part in name.split_inclusive(ends) {
        let word = part.trim_end_matches(ends);
        out.push_str(&word_of_name(word));
        out.push_str(&part[word.len()..]);
    }
    out
}

fn word_of_name(word: &str) -> String {
    if word.contains("://") {
        return word.to_string();
    }
    let host = word.split(['/', '?', '#']).next().unwrap_or("");
    let place = host.rsplit('@').next().unwrap_or(host);
    let site = place.split(':').next().unwrap_or("").rsplit_once('.').is_some_and(|(before, last)| {
        last.len() > 1
            && last.chars().all(|c| c.is_ascii_alphabetic())
            && before.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.'))
            && !before.is_empty()
    });
    if site && word.len() > host.len() {
        // (a long run of letters and digits: a key, as alert boxes have in their path)
        let key = |s: &str| {
            s.len() >= 16
                && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '='))
                && s.contains(|c: char| c.is_ascii_digit())
                && s.contains(|c: char| c.is_ascii_alphabetic())
        };
        let held = tells(word) || word[host.len()..].split(['/', '?', '#', '&']).any(key);
        return if held { place.to_string() } else { word.to_string() };
    }
    let mut out: Vec<String> = Vec::new();
    for pair in word.split('&') {
        match pair.split_once('=') {
            Some((k, v)) if !v.is_empty() && named_surely(k) => out.push(format!("{k}=")),
            _ => out.push(pair.to_string()),
        }
    }
    out.join("&")
}

/// [`name`], for a file called `file` (its extension stays).
pub fn file_name(file: &str) -> String {
    match file.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => format!("{}.{ext}", name(stem)),
        _ => name(file),
    }
}

/// Whether the address `url` says it holds a secret: who signs in, or a value in its query named as
/// one (its path can hold one unsaid).
pub fn tells(url: &str) -> bool {
    let rest = url.split_once("://").map_or(url, |r| r.1);
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    let query = rest.split_once('?').map_or("", |q| q.1).split('#').next().unwrap_or("");
    host.contains('@') || query.split('&').filter_map(|p| p.split_once('=')).any(|(k, v)| named(k) && !v.is_empty())
}

/// The path `path` with each folder's and the file's name kept as [`name`] keeps it.
pub fn path(path: &str) -> String {
    let parts: Vec<String> = path.split('/').map(file_name).collect();
    parts.join("/")
}

/// Whether `s` is a file's or folder's whole path.
fn is_path(s: &str) -> bool {
    !s.contains(['\n', '{', ';']) && (s.starts_with('/') || s.get(1..3).is_some_and(|d| matches!(d, ":\\" | ":/")))
}

fn walk(v: &mut Value, secret: fn(&str) -> bool) {
    match v {
        Value::Object(map) => {
            for (k, v) in map.iter_mut() {
                match v {
                    Value::String(_) | Value::Number(_) if secret(k) => *v = Value::String(String::new()),
                    _ => walk(v, secret),
                }
            }
        }
        Value::Array(all) => all.iter_mut().for_each(|v| walk(v, secret)),
        Value::String(s) if s.contains("://") => *s = text(s),
        Value::String(s) if is_path(s) => *s = path(s),
        _ => {}
    }
}

/// Takes the secrets out of a source's settings.
pub fn clean(settings: &mut Value) {
    walk(settings, named);
}

/// Takes the secrets out of an effect's settings (its "key" is a note or a colour).
pub fn clean_effect(settings: &mut Value) {
    walk(settings, named_surely);
}
