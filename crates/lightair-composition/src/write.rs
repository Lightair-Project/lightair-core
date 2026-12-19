//! Moving and trimming an element in the file itself.

use crate::scan::{self, ScanTag};
use crate::{Error, text};

/// `html` with the element whose `id` is `id` given a new `data-start` and/or `data-duration`
/// (seconds; `None` leaves that one as it is). Only those attribute values change: every other
/// byte of the file, the tag's other attributes, quotes and spacing included, stays as it was. A
/// missing attribute is added after the tag's last attribute, in double quotes. A relative start
/// (`intro + 2`) is replaced by seconds.
///
/// Fails when no element has that id, or a time is negative or not finite (a duration must be
/// greater than 0). With several elements of that id, the first is changed ([`crate::lint`]
/// reports duplicate ids).
pub fn move_element(html: &str, id: &str, start_s: Option<f64>, duration_s: Option<f64>) -> Result<String, Error> {
    if let Some(s) = start_s
        && !(s.is_finite() && s >= 0.0)
    {
        return Err(Error::InvalidTime(format!("a start must be 0 or more seconds, not {s}")));
    }
    if let Some(d) = duration_s
        && !(d.is_finite() && d > 0.0)
    {
        return Err(Error::InvalidTime(format!("a duration must be more than 0 seconds, not {d}")));
    }
    let tags = scan::scan(html);
    let tag = tags
        .iter()
        .find(|t| t.attr("id").and_then(|a| a.value.clone()).is_some_and(|v| decode(&html[v]).trim() == id))
        .ok_or_else(|| Error::NoElement(id.to_string()))?;

    // (byte range to replace, new text), applied from the end so earlier offsets hold
    let mut edits: Vec<(std::ops::Range<usize>, String)> = Vec::new();
    for (name, value) in [("data-start", start_s), ("data-duration", duration_s)] {
        let Some(value) = value else { continue };
        let value = text::format_seconds(value);
        edits.push(edit(tag, name, &value));
    }
    // last in the file first; two insertions at one place: duration first, so start lands before it
    edits.reverse();
    edits.sort_by_key(|(r, _)| std::cmp::Reverse(r.start));
    let mut out = html.to_string();
    for (range, text) in edits {
        out.replace_range(range, &text);
    }
    Ok(out)
}

/// The edit that gives `tag`'s attribute `name` the value `value`.
fn edit(tag: &ScanTag, name: &str, value: &str) -> (std::ops::Range<usize>, String) {
    match tag.attr(name) {
        Some(a) => match &a.value {
            Some(v) => (v.clone(), value.to_string()),
            None => (a.name_span.clone(), format!("{name}=\"{value}\"")),
        },
        None => {
            let at = tag.attrs.last().map_or(tag.name_end, |a| a.end);
            (at..at, format!(" {name}=\"{value}\""))
        }
    }
}

/// The character references an `id` may hold, decoded (`&amp;`, `&quot;`, `&#39;`, `&#x27;`).
fn decode(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(p) = rest.find('&') {
        out.push_str(&rest[..p]);
        rest = &rest[p..];
        let Some(semi) = rest.find(';').filter(|&q| q <= 10) else {
            out.push('&');
            rest = &rest[1..];
            continue;
        };
        let entity = &rest[1..semi];
        let ch = match entity {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            _ => entity
                .strip_prefix("#x")
                .or_else(|| entity.strip_prefix("#X"))
                .and_then(|h| u32::from_str_radix(h, 16).ok())
                .or_else(|| entity.strip_prefix('#').and_then(|d| d.parse().ok()))
                .and_then(char::from_u32),
        };
        match ch {
            Some(c) => {
                out.push(c);
                rest = &rest[semi + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}
