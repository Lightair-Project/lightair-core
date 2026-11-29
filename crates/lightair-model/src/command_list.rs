//! Every [`Command`](crate::Command) with its fields and their types, read from this crate's own
//! source, so an agent writing commands (the remote API's `commands.list`) sees exactly what the
//! journal takes.

use serde_json::{Value, json};

const SOURCE: &str = include_str!("command.rs");

/// What a field's type means in JSON.
fn json_type(ty: &str) -> String {
    let ty = ty.trim();
    if let Some(inner) = ty.strip_prefix("Option<").and_then(|t| t.strip_suffix('>')) {
        return format!("{} or null", json_type(inner));
    }
    if let Some(inner) = ty.strip_prefix("Vec<").and_then(|t| t.strip_suffix('>')) {
        return format!("array of {}", json_type(inner));
    }
    match ty {
        "Id" => "id (a string from get_workspace)".into(),
        "String" => "string".into(),
        "bool" => "boolean".into(),
        "f32" | "f64" => "number".into(),
        "u8" | "u16" | "u32" | "u64" | "usize" | "i32" | "i64" => "integer".into(),
        "serde_json::Value" => {
            "object (settings: only the keys to change, merged unless the command says it replaces)".into()
        }
        t => format!("{} object (its shape as get_workspace shows one)", t.rsplit("::").next().unwrap_or(t)),
    }
}

/// `[{name, about, fields: [{name, type, about}], example}]`, filtered to names containing
/// `filter` (any case) when given.
pub fn command_list(filter: Option<&str>) -> Value {
    let start = SOURCE.find("pub enum Command {").map_or(0, |i| i + "pub enum Command {".len());
    let body = &SOURCE[start..];
    let body = &body[..body.find("\n}\n").unwrap_or(body.len())];
    let filter = filter.map(str::to_lowercase);
    let mut out: Vec<Value> = vec![];
    let mut doc: Vec<String> = vec![];
    let mut current: Option<(String, String, Vec<Value>)> = None;
    let mut field_doc: Vec<String> = vec![];
    let finish = |c: Option<(String, String, Vec<Value>)>, out: &mut Vec<Value>| {
        let Some((name, about, fields)) = c else { return };
        if filter.as_ref().is_some_and(|f| !name.to_lowercase().contains(f)) {
            return;
        }
        let example: serde_json::Map<String, Value> = fields
            .iter()
            .filter_map(|f| {
                f["name"].as_str().map(|n| (n.to_owned(), json!(format!("<{}>", f["type"].as_str().unwrap_or("")))))
            })
            .collect();
        let example = if fields.is_empty() { json!(name) } else { json!({ name.clone(): example }) };
        out.push(json!({"name": name, "about": about, "fields": fields, "example": example}));
    };
    for line in body.lines() {
        let indent = line.len() - line.trim_start().len();
        let t = line.trim();
        if t.starts_with("#[") || t.is_empty() {
            continue;
        }
        if indent == 4 {
            if let Some(d) = t.strip_prefix("///") {
                doc.push(d.trim().to_owned());
                continue;
            }
            if t == "}," || t == "}" {
                finish(current.take(), &mut out);
                continue;
            }
            // a new variant: `Name {`, `Name,` or `Name(…),`
            let name: String = t.chars().take_while(|c| c.is_alphanumeric() || *c == '_').collect();
            if name.is_empty() {
                continue;
            }
            finish(current.take(), &mut out);
            let about = doc.join(" ");
            doc.clear();
            if t.ends_with('{') {
                current = Some((name, about, vec![]));
            } else {
                finish(Some((name, about, vec![])), &mut out);
            }
        } else if indent >= 8
            && let Some((_, _, fields)) = current.as_mut()
        {
            if let Some(d) = t.strip_prefix("///") {
                field_doc.push(d.trim().to_owned());
                continue;
            }
            if let Some((name, ty)) = t.trim_end_matches(',').split_once(':') {
                fields.push(json!({"name": name.trim(), "type": json_type(ty), "about": field_doc.join(" ")}));
            }
            field_doc.clear();
        }
    }
    finish(current.take(), &mut out);
    Value::Array(out)
}
