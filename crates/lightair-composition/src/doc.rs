//! The file as a list of elements with their parents, read by html5ever's tokenizer (attribute
//! values decoded as a browser decodes them), and the raw text of each `<script>` and `<style>`.
//!
//! Only as much of HTML's tree building as compositions need: void elements, end tags closing
//! what they name, `<p>` and `<li>` closed by what closes them. The composition's own elements
//! (`data-*` attributes, scripts, styles) sit where a browser puts them.

use std::cell::RefCell;

use html5ever::tendril::StrTendril;
use html5ever::tokenizer::states::RawKind;
use html5ever::tokenizer::{BufferQueue, TagKind, Token, TokenSink, TokenSinkResult, Tokenizer, TokenizerOpts};

use crate::scan::{self, RAW_TEXT, ScanTag};

/// An element.
#[derive(Debug, Clone)]
pub(crate) struct Node {
    /// Lowercase.
    pub name: String,
    /// Names lowercase, values decoded.
    pub attrs: Vec<(String, String)>,
    pub parent: Option<usize>,
    /// 1-based line of its start tag's `<`.
    pub line: usize,
    /// A raw text element's text (`<script>`, `<style>`…).
    pub text: String,
    /// The line its text starts on.
    pub text_line: usize,
    /// Written `<… />`.
    pub self_closing: bool,
}

impl Node {
    pub fn attr(&self, name: &str) -> Option<&str> {
        self.attrs.iter().find(|(n, _)| n == name).map(|(_, v)| v.as_str())
    }

    pub fn has(&self, name: &str) -> bool {
        self.attrs.iter().any(|(n, _)| n == name)
    }

    pub fn id(&self) -> Option<&str> {
        self.attr("id").map(str::trim).filter(|s| !s.is_empty())
    }

    /// The element as a message shows it: `<div id="title">`, `<video src="a.mp4">`, `<p>`.
    pub fn describe(&self) -> String {
        for key in ["id", "data-composition-id", "src", "class"] {
            if let Some(v) = self.attr(key) {
                let v: String = v.chars().take(60).collect();
                return format!("<{} {key}=\"{v}\">", self.name);
            }
        }
        format!("<{}>", self.name)
    }
}

#[derive(Debug, Default)]
pub(crate) struct Doc {
    pub nodes: Vec<Node>,
    pub doctype: bool,
}

impl Doc {
    /// `i`'s ancestors, nearest first.
    pub fn ancestors(&self, i: usize) -> impl Iterator<Item = usize> + '_ {
        std::iter::successors(self.nodes[i].parent, |&p| self.nodes[p].parent)
    }

    /// The nearest ancestor of `i` (not `i`) that is a composition (has `data-composition-id`).
    pub fn scope_of(&self, i: usize) -> Option<usize> {
        self.ancestors(i).find(|&a| self.nodes[a].has("data-composition-id"))
    }

    pub fn in_template(&self, i: usize) -> bool {
        self.ancestors(i).any(|a| self.nodes[a].name == "template")
    }

    pub fn children(&self, i: usize) -> impl Iterator<Item = usize> + '_ {
        (i + 1..self.nodes.len()).filter(move |&c| self.nodes[c].parent == Some(i))
    }

    pub fn find(&self, name: &str) -> Option<usize> {
        self.nodes.iter().position(|n| n.name == name)
    }
}

const VOID: &[&str] = &[
    "area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "source", "track", "wbr", "param",
    "keygen",
];

/// Start tags that close an open `<p>`.
const CLOSES_P: &[&str] = &[
    "address",
    "article",
    "aside",
    "blockquote",
    "details",
    "div",
    "dl",
    "fieldset",
    "figure",
    "footer",
    "form",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "header",
    "hr",
    "main",
    "nav",
    "ol",
    "p",
    "pre",
    "section",
    "table",
    "ul",
];

struct Sink {
    state: RefCell<State>,
}

#[derive(Default)]
struct State {
    doc: Doc,
    stack: Vec<usize>,
    /// The raw text element being read.
    raw: Option<usize>,
    scanned: Vec<ScanTag>,
    next_scan: usize,
}

impl TokenSink for Sink {
    type Handle = ();

    fn process_token(&self, token: Token, line: u64) -> TokenSinkResult<()> {
        let mut guard = self.state.borrow_mut();
        let st = &mut *guard;
        let line = line as usize;
        match token {
            Token::DoctypeToken(_) => st.doc.doctype = true,
            Token::TagToken(tag) if tag.kind == TagKind::StartTag => {
                let name = tag.name.to_string();
                let attrs: Vec<(String, String)> =
                    tag.attrs.iter().map(|a| (a.name.local.to_string(), a.value.to_string())).collect();
                // the tag's first line, from the scanner (html5ever's line is its `>`'s)
                let mut first_line = line;
                let from = st.next_scan;
                if let Some(k) = (from..(from + 4).min(st.scanned.len())).find(|&k| st.scanned[k].name == name) {
                    first_line = st.scanned[k].line;
                    st.next_scan = k + 1;
                }
                if let Some(&top) = st.stack.last() {
                    let top_name = st.doc.nodes[top].name.as_str();
                    if (top_name == "p" && CLOSES_P.contains(&name.as_str())) || (top_name == "li" && name == "li") {
                        st.stack.pop();
                    }
                }
                let foreign = st.stack.iter().any(|&s| matches!(st.doc.nodes[s].name.as_str(), "svg" | "math"));
                let parent = st.stack.last().copied();
                let idx = st.doc.nodes.len();
                st.doc.nodes.push(Node {
                    name: name.clone(),
                    attrs,
                    parent,
                    line: first_line,
                    text: String::new(),
                    text_line: line,
                    self_closing: tag.self_closing,
                });
                let closed = VOID.contains(&name.as_str()) || (tag.self_closing && foreign);
                if !closed {
                    st.stack.push(idx);
                }
                if RAW_TEXT.contains(&name.as_str()) && !closed {
                    st.raw = Some(idx);
                    return TokenSinkResult::RawData(match name.as_str() {
                        "script" => RawKind::ScriptData,
                        "textarea" | "title" => RawKind::Rcdata,
                        _ => RawKind::Rawtext,
                    });
                }
                if name == "plaintext" {
                    return TokenSinkResult::Plaintext;
                }
            }
            Token::TagToken(tag) => {
                st.raw = None;
                let name = tag.name.to_string();
                if let Some(pos) = st.stack.iter().rposition(|&s| st.doc.nodes[s].name == name) {
                    st.stack.truncate(pos);
                }
            }
            Token::CharacterTokens(text) => {
                if let Some(r) = st.raw {
                    st.doc.nodes[r].text.push_str(&text);
                }
            }
            _ => {}
        }
        TokenSinkResult::Continue
    }
}

/// Reads `html`.
pub(crate) fn parse(html: &str) -> Doc {
    let sink = Sink { state: RefCell::new(State { scanned: scan::scan(html), ..State::default() }) };
    let tokenizer = Tokenizer::new(sink, TokenizerOpts::default());
    let queue = BufferQueue::default();
    queue.push_back(StrTendril::from_slice(html));
    // the sink never pauses the tokenizer, but feed again if it ever stops early
    for _ in 0..4 {
        let _ = tokenizer.feed(&queue);
        if queue.is_empty() {
            break;
        }
    }
    tokenizer.end();
    tokenizer.sink.state.into_inner().doc
}
