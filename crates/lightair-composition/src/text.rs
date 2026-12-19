//! Small readers shared by the reader and the linter: numbers as the format writes them, and
//! scripts and styles with their comments blanked so a word in a comment is never taken for code.

/// Seconds (or any plain number): `2`, `2.5`, `-1`. Not `2s`, not `NaN`, not infinite.
pub(crate) fn seconds(s: &str) -> Option<f64> {
    let t = s.trim();
    if t.is_empty() || !t.bytes().all(|c| c.is_ascii_digit() || matches!(c, b'.' | b'-' | b'+' | b'e' | b'E')) {
        return None;
    }
    t.parse::<f64>().ok().filter(|v| v.is_finite())
}

/// The number a value starts with (`"0.5"` → 0.5, `"80%"` → 80): how HyperFrames reads
/// `data-volume`. `None` when it starts with none.
pub(crate) fn leading_number(s: &str) -> Option<f64> {
    let t = s.trim();
    let b = t.as_bytes();
    let mut end = 0;
    if end < b.len() && (b[end] == b'-' || b[end] == b'+') {
        end += 1;
    }
    let digits_from = end;
    while end < b.len() && b[end].is_ascii_digit() {
        end += 1;
    }
    if end < b.len() && b[end] == b'.' {
        end += 1;
        while end < b.len() && b[end].is_ascii_digit() {
            end += 1;
        }
    }
    if end == digits_from || &t[digits_from..end] == "." {
        return None;
    }
    t[..end].parse::<f64>().ok()
}

/// A frame rate: `30`, `29.97`, `30000/1001`. Exact as (numerator, denominator); the NTSC rates
/// written as decimals (23.976, 29.97, 59.94) become their exact /1001 fractions.
pub(crate) fn frame_rate(s: &str) -> Option<(u32, u32)> {
    let t = s.trim();
    let (n, d) = if let Some((a, b)) = t.split_once('/') {
        let a: u32 = a.trim().parse().ok()?;
        let b: u32 = b.trim().parse().ok()?;
        (a, b)
    } else {
        let v: f64 = seconds(t)?;
        if v <= 0.0 {
            return None;
        }
        if (v - v.round()).abs() < 1e-9 {
            (v.round() as u32, 1)
        } else {
            let whole = (v * 1.001).round();
            if (whole * 1000.0 / 1001.0 - v).abs() < 0.005 {
                ((whole as u32) * 1000, 1001)
            } else {
                ((v * 1000.0).round() as u32, 1000)
            }
        }
    };
    if n == 0 || d == 0 {
        return None;
    }
    let g = gcd(n, d);
    let (n, d) = (n / g, d / g);
    let rate = n as f64 / d as f64;
    (rate > 0.0 && rate <= 240.0).then_some((n, d))
}

fn gcd(a: u32, b: u32) -> u32 {
    if b == 0 { a } else { gcd(b, a % b) }
}

/// A size in pixels: `1920` (or `1920px`), 1 to 16384.
pub(crate) fn pixels(s: &str) -> Option<u32> {
    let t = s.trim();
    let t = t.strip_suffix("px").unwrap_or(t);
    t.trim().parse::<u32>().ok().filter(|v| (1..=16384).contains(v))
}

/// A whole number (`data-track-index`).
pub(crate) fn whole(s: &str) -> Option<i32> {
    s.trim().parse::<i32>().ok()
}

/// Seconds written back into a file: microseconds at most, no trailing zeros (`2.5`, `3`).
pub(crate) fn format_seconds(v: f64) -> String {
    let r = (v * 1e6).round() / 1e6;
    let r = if r == 0.0 { 0.0 } else { r }; // no "-0"
    format!("{r}")
}

/// 1-based line of byte `offset` in `text`, counting from `first_line`.
pub(crate) fn line_in(text: &str, offset: usize, first_line: usize) -> usize {
    first_line + text.as_bytes()[..offset.min(text.len())].iter().filter(|&&c| c == b'\n').count()
}

/// A script with its comments turned into spaces (newlines kept, so offsets and lines stay).
/// Strings and template literals are kept as they are.
pub(crate) fn blank_js_comments(src: &str) -> String {
    let b = src.as_bytes();
    let mut out = b.to_vec();
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            q @ (b'"' | b'\'' | b'`') => {
                i += 1;
                while i < b.len() && b[i] != q {
                    if b[i] == b'\\' {
                        i += 1;
                    } else if q != b'`' && b[i] == b'\n' {
                        break;
                    }
                    i += 1;
                }
                i += 1;
            }
            b'/' if b.get(i + 1) == Some(&b'/') => {
                while i < b.len() && b[i] != b'\n' {
                    out[i] = b' ';
                    i += 1;
                }
            }
            b'/' if b.get(i + 1) == Some(&b'*') => {
                let end = src[i + 2..].find("*/").map_or(b.len(), |p| i + 2 + p + 2);
                blank(&mut out, i, end);
                i = end;
            }
            _ => i += 1,
        }
    }
    String::from_utf8(out).unwrap_or_else(|_| src.to_string())
}

/// A stylesheet with its `/* */` comments turned into spaces.
pub(crate) fn blank_css_comments(src: &str) -> String {
    let mut out = src.as_bytes().to_vec();
    let mut from = 0;
    while let Some(p) = src[from..].find("/*") {
        let start = from + p;
        let end = src[start + 2..].find("*/").map_or(src.len(), |q| start + 2 + q + 2);
        blank(&mut out, start, end);
        from = end;
    }
    String::from_utf8(out).unwrap_or_else(|_| src.to_string())
}

fn blank(out: &mut [u8], from: usize, to: usize) {
    let to = to.min(out.len());
    for c in &mut out[from..to] {
        if *c != b'\n' && *c != b'\r' {
            *c = b' ';
        }
    }
}

pub(crate) fn is_ident(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_' || c == b'$'
}

/// Where `needle` appears in `text` as code: not right after a letter, digit, `_`, `$` or `.`
/// (so `Math.random` doesn't match `myMath.random`, nor `setTimeout` `mySetTimeout`).
pub(crate) fn find_code(text: &str, needle: &str) -> Vec<usize> {
    let b = text.as_bytes();
    let mut found = Vec::new();
    let mut from = 0;
    while let Some(p) = text[from..].find(needle) {
        let at = from + p;
        if at == 0 || !(is_ident(b[at - 1]) || b[at - 1] == b'.') {
            found.push(at);
        }
        from = at + needle.len();
    }
    found
}

/// The first byte at or after `i` that isn't whitespace.
pub(crate) fn skip_space(b: &[u8], mut i: usize) -> usize {
    while i < b.len() && b[i].is_ascii_whitespace() {
        i += 1;
    }
    i
}

/// The text inside the brackets that open at `open` (a `(`, `[` or `{`), and the byte after the
/// closing one. Strings are skipped.
pub(crate) fn bracketed(text: &str, open: usize) -> Option<(&str, usize)> {
    let b = text.as_bytes();
    let mut depth = 0usize;
    let mut i = open;
    while i < b.len() {
        match b[i] {
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some((&text[open + 1..i], i + 1));
                }
            }
            q @ (b'"' | b'\'' | b'`') => {
                i += 1;
                while i < b.len() && b[i] != q {
                    if b[i] == b'\\' {
                        i += 1;
                    }
                    i += 1;
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// `%20` and the like decoded (asset paths in `src`).
pub(crate) fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && let Some(v) = s.get(i + 1..i + 3).and_then(|h| u8::from_str_radix(h, 16).ok())
        {
            out.push(v);
            i += 3;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| s.to_string())
}

/// Whether a `src`/`href`/`url()` names a file on the network.
pub(crate) fn is_remote(url: &str) -> bool {
    let u = url.trim().to_ascii_lowercase();
    u.starts_with("http://") || u.starts_with("https://") || u.starts_with("//")
}

/// Whether a `src`/`href`/`url()` names a local file in the composition's folder (not data:,
/// blob:, a fragment, a template placeholder or the network).
pub(crate) fn is_local_file(url: &str) -> bool {
    let u = url.trim();
    let lower = u.to_ascii_lowercase();
    !(u.is_empty()
        || is_remote(u)
        || u.starts_with('#')
        || u.contains("{{")
        || u.contains("${")
        || ["data:", "blob:", "about:", "javascript:", "mailto:"].iter().any(|p| lower.starts_with(p)))
}

/// A local URL as a path relative to the folder: query and fragment dropped, `%xx` decoded, a
/// leading `/` (the project's root) and `./` removed.
pub(crate) fn local_path(url: &str) -> String {
    let u = url.trim();
    let u = u.split(['?', '#']).next().unwrap_or("");
    let u = percent_decode(u);
    let u = u.trim_start_matches('/');
    u.strip_prefix("./").unwrap_or(u).to_string()
}

/// Whether a relative path climbs out of its folder (`../x` at the top).
pub(crate) fn escapes(rel: &str) -> bool {
    let mut depth = 0i32;
    for part in rel.split(['/', '\\']) {
        match part {
            "" | "." => {}
            ".." => {
                depth -= 1;
                if depth < 0 {
                    return true;
                }
            }
            _ => depth += 1,
        }
    }
    false
}
