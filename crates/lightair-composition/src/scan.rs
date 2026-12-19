//! Start tags with their places in the file, byte by byte: where each tag and each attribute's
//! name and value sit, so [`crate::move_element`] can change one value and keep every other byte,
//! and the reader can give a tag's first line (html5ever's tokenizer gives the line of its `>`).
//!
//! It reads tags as browsers do for the cases compositions meet: comments, doctypes and end tags
//! are skipped, and the text of `<script>`, `<style>`, `<textarea>`, `<title>` and the other raw
//! text elements is never read as tags.

use std::ops::Range;

/// Elements whose text is raw: no tags inside until their own end tag.
pub(crate) const RAW_TEXT: &[&str] = &["script", "style", "textarea", "title", "xmp", "iframe", "noembed", "noframes"];

/// A start tag.
#[derive(Debug, Clone)]
pub(crate) struct ScanTag {
    /// Lowercase.
    pub name: String,
    /// The `<`.
    pub start: usize,
    /// The byte after the tag's name.
    pub name_end: usize,
    /// The byte after the `>`.
    pub end: usize,
    /// 1-based line of the `<`.
    pub line: usize,
    pub attrs: Vec<ScanAttr>,
}

/// An attribute of a start tag.
#[derive(Debug, Clone)]
pub(crate) struct ScanAttr {
    /// Lowercase.
    pub name: String,
    pub name_span: Range<usize>,
    /// The value's bytes, inside its quotes if it has them. `None`: the attribute has no value.
    pub value: Option<Range<usize>>,
    /// The byte after the whole attribute (after the closing quote, if any).
    pub end: usize,
}

impl ScanTag {
    pub fn attr<'a>(&'a self, name: &str) -> Option<&'a ScanAttr> {
        self.attrs.iter().find(|a| a.name == name)
    }
}

/// Every start tag in `html`, in order.
pub(crate) fn scan(html: &str) -> Vec<ScanTag> {
    let b = html.as_bytes();
    let n = b.len();
    let mut tags = Vec::new();
    let mut i = 0;
    let mut line = 1;
    let mut counted = 0; // `line` is the line of byte `counted`
    let mut line_at = |pos: usize| {
        line += b[counted..pos].iter().filter(|&&c| c == b'\n').count();
        counted = pos;
        line
    };
    while i < n {
        let Some(off) = b[i..].iter().position(|&c| c == b'<') else { break };
        i += off;
        let rest = &b[i..];
        if rest.starts_with(b"<!--") {
            i = find(b, i + 4, b"-->").map_or(n, |p| p + 3);
        } else if rest.starts_with(b"<!") || rest.starts_with(b"<?") {
            i = find(b, i + 2, b">").map_or(n, |p| p + 1);
        } else if rest.starts_with(b"</") {
            i = find(b, i + 2, b">").map_or(n, |p| p + 1);
        } else if rest.len() > 1 && rest[1].is_ascii_alphabetic() {
            let Some(tag) = start_tag(b, i) else { break };
            let mut tag = tag;
            tag.line = line_at(tag.start);
            i = tag.end;
            if RAW_TEXT.contains(&tag.name.as_str()) {
                i = raw_end(b, i, tag.name.as_bytes()).unwrap_or(n);
            } else if tag.name == "plaintext" {
                tags.push(tag);
                break;
            }
            tags.push(tag);
        } else {
            i += 1;
        }
    }
    tags
}

fn find(b: &[u8], from: usize, needle: &[u8]) -> Option<usize> {
    if from > b.len() {
        return None;
    }
    b[from..].windows(needle.len()).position(|w| w == needle).map(|p| p + from)
}

/// Where the raw text that starts at `from` ends: its `</name` (any case) followed by a space, `/`
/// or `>`.
fn raw_end(b: &[u8], from: usize, name: &[u8]) -> Option<usize> {
    let mut i = from;
    while let Some(p) = find(b, i, b"</") {
        let after = p + 2 + name.len();
        if after <= b.len()
            && b[p + 2..after].eq_ignore_ascii_case(name)
            && b.get(after).is_none_or(|c| c.is_ascii_whitespace() || *c == b'/' || *c == b'>')
        {
            return Some(p);
        }
        i = p + 2;
    }
    None
}

/// The start tag at `start` (a `<` and a letter). `None` if the file ends inside it.
fn start_tag(b: &[u8], start: usize) -> Option<ScanTag> {
    let n = b.len();
    let mut i = start + 1;
    while i < n && !b[i].is_ascii_whitespace() && b[i] != b'/' && b[i] != b'>' {
        i += 1;
    }
    let name = String::from_utf8_lossy(&b[start + 1..i]).to_ascii_lowercase();
    let name_end = i;
    let mut attrs = Vec::new();
    loop {
        while i < n && (b[i].is_ascii_whitespace() || b[i] == b'/') {
            i += 1;
        }
        if i >= n {
            return None;
        }
        if b[i] == b'>' {
            return Some(ScanTag { name, start, name_end, end: i + 1, line: 0, attrs });
        }
        // an attribute's name: up to a space, `/`, `>` or `=` (a leading `=` belongs to the name)
        let name_start = i;
        i += 1;
        while i < n && !b[i].is_ascii_whitespace() && !matches!(b[i], b'/' | b'>' | b'=') {
            i += 1;
        }
        let name_span = name_start..i;
        let mut j = i;
        while j < n && b[j].is_ascii_whitespace() {
            j += 1;
        }
        let (value, end) = if j < n && b[j] == b'=' {
            j += 1;
            while j < n && b[j].is_ascii_whitespace() {
                j += 1;
            }
            if j >= n {
                return None;
            }
            if b[j] == b'"' || b[j] == b'\'' {
                let q = b[j];
                let close = b[j + 1..].iter().position(|&c| c == q).map(|p| p + j + 1)?;
                (Some(j + 1..close), close + 1)
            } else {
                let vs = j;
                while j < n && !b[j].is_ascii_whitespace() && b[j] != b'>' {
                    j += 1;
                }
                (Some(vs..j), j)
            }
        } else {
            (None, i)
        };
        attrs.push(ScanAttr {
            name: String::from_utf8_lossy(&b[name_span.clone()]).to_ascii_lowercase(),
            name_span,
            value,
            end,
        });
        i = end;
    }
}
