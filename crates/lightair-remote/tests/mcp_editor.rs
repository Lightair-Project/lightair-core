//! The Editor's MCP tools as agents get them (`mcp::tool_table`, PiAir's table, and the
//! `tools/list` answer): each action reaches a method the desktop answers, every such method is
//! reachable, the hints say what the tools do, and what they need is declared. No app, no port.

use lightair_remote::mcp;
use serde_json::Value;

/// The `editor.*` methods the desktop answers (lightair: `editor/api.rs`, through
/// `shell/api_editor.rs`), its events aside. A method renamed or gone on either side breaks the
/// agents that call it: change this list with the desktop.
const DESKTOP: &[&str] = &[
    "editor.adjustment.add",
    "editor.blocks.list",
    "editor.canvas.set",
    "editor.canvases.add",
    "editor.canvases.delete",
    "editor.canvases.list",
    "editor.canvases.select",
    "editor.captions.add",
    "editor.captions.make",
    "editor.clip.add",
    "editor.clip.compound",
    "editor.clip.delete",
    "editor.clip.key",
    "editor.clip.move",
    "editor.clip.set",
    "editor.clip.split",
    "editor.clip.trim",
    "editor.command",
    "editor.commands",
    "editor.compose.mask.add",
    "editor.compose.mask.remove",
    "editor.compose.mask.set",
    "editor.compose.set",
    "editor.compositions.check",
    "editor.compositions.lint",
    "editor.compositions.list",
    "editor.compositions.new",
    "editor.compositions.reload",
    "editor.compositions.set",
    "editor.export.cancel",
    "editor.export.start",
    "editor.export.status",
    "editor.export.still",
    "editor.export.youtube.get",
    "editor.export.youtube.set",
    "editor.layouts.add",
    "editor.layouts.list",
    "editor.layouts.remove",
    "editor.layouts.set",
    "editor.levels",
    "editor.looks.animation",
    "editor.looks.catalog",
    "editor.looks.effect.add",
    "editor.looks.effect.remove",
    "editor.looks.effect.set",
    "editor.looks.filter",
    "editor.looks.transition",
    "editor.markers.add",
    "editor.markers.list",
    "editor.markers.remove",
    "editor.media.add",
    "editor.media.list",
    "editor.media.set",
    "editor.multicam.cut",
    "editor.multicam.make",
    "editor.multicam.sound",
    "editor.multicams.list",
    "editor.projects.delete",
    "editor.projects.list",
    "editor.projects.new",
    "editor.projects.open",
    "editor.projects.rename",
    "editor.projects.save_copy",
    "editor.range.clear",
    "editor.range.set",
    "editor.redo",
    "editor.seek",
    "editor.snapshot",
    "editor.sound.duck_as_keys",
    "editor.sound.ducking",
    "editor.sound.effect.add",
    "editor.sound.effect.remove",
    "editor.sound.effect.set",
    "editor.sound.list",
    "editor.sound.voice",
    "editor.templates.list",
    "editor.templates.new",
    "editor.templates.save",
    "editor.text.add",
    "editor.timeline.get",
    "editor.track.set",
    "editor.tracking.follow",
    "editor.tracking.start",
    "editor.tracking.status",
    "editor.undo",
    "editor.variables.bind",
    "editor.variables.declare",
    "editor.variables.delete",
    "editor.variables.list",
    "editor.variables.set",
    "editor.words.cut",
    "editor.words.get",
    "editor.words.status",
    "editor.words.tighten",
    "editor.words.transcribe",
    "editor.zooms.add",
    "editor.zooms.list",
    "editor.zooms.remove",
    "editor.zooms.set",
    "editor.zooms.show",
];

/// The Editor's tools in PiAir's table.
fn editor_tools() -> Vec<Value> {
    let table = mcp::tool_table();
    let tools: Vec<Value> =
        table.as_array().unwrap().iter().filter(|t| t["name"].as_str().unwrap().contains("editor")).cloned().collect();
    assert!(tools.len() >= 24, "the Editor's tools: {}", tools.len());
    tools
}

/// Each (tool, action or "", method, the arguments the action adds).
fn routes() -> Vec<(String, String, String, Value)> {
    let mut out = Vec::new();
    for t in editor_tools() {
        let name = t["name"].as_str().unwrap().to_string();
        let actions = t["actions"].as_object().unwrap();
        if actions.is_empty() {
            out.push((name.clone(), String::new(), t["method"].as_str().unwrap().to_string(), Value::Null));
        }
        for (action, a) in actions {
            out.push((name.clone(), action.clone(), a["method"].as_str().unwrap().to_string(), a["args"].clone()));
        }
    }
    out
}

/// The `tools/list` answer's Editor tools, by name, as an agent sees them.
fn listed(name: &str) -> Value {
    let answer = mcp::answer_without_app(br#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#).unwrap();
    let v: Value = serde_json::from_str(&answer).unwrap();
    v["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == name)
        .unwrap_or_else(|| panic!("{name}"))
        .clone()
}

#[test]
fn every_editor_tool_reaches_a_method_the_desktop_answers() {
    for (tool, action, method, args) in routes() {
        assert!(DESKTOP.contains(&method.as_str()), "{tool} {action}: {method} isn't a method the desktop answers");
        // one method for all of a compound's actions: the action named goes with it
        if method == "editor.clip.compound" {
            assert_eq!(args["action"], action.as_str(), "{tool} {action}");
        }
    }
}

#[test]
fn every_method_the_desktop_answers_is_reachable_by_an_agent() {
    let reached: Vec<String> = routes().into_iter().map(|(.., m, _)| m).collect();
    let missing: Vec<&&str> = DESKTOP.iter().filter(|m| !reached.iter().any(|r| r == **m)).collect();
    assert!(missing.is_empty(), "no tool reaches {missing:?}");
}

#[test]
fn the_editor_tools_hints_say_what_they_do() {
    let hint = |name: &str, h: &str| listed(name)["annotations"][h].as_bool().unwrap();
    for t in ["delete_editor_project", "delete_editor_canvas"] {
        assert!(hint(t, "destructiveHint") && !hint(t, "readOnlyHint"), "{t}: destructive (the person is asked)");
    }
    for t in ["editor_status", "editor_timeline"] {
        assert!(hint(t, "readOnlyHint") && !hint(t, "destructiveHint"), "{t}: reads only");
    }
    assert!(!hint("editor_seek", "readOnlyHint"), "editor_seek moves the playhead");
    for t in editor_tools() {
        let name = t["name"].as_str().unwrap();
        assert!(!hint(name, "openWorldHint"), "{name}: nothing reaches outside the computer");
        if !name.starts_with("delete_") {
            assert!(!hint(name, "destructiveHint"), "{name}: every other change is an undo step");
        }
    }
}

#[test]
fn the_editor_tools_declare_what_they_need() {
    let required = |name: &str| -> Vec<String> {
        listed(name)["inputSchema"]["required"].as_array().unwrap().iter().map(|v| v.as_str().unwrap().into()).collect()
    };
    for (tool, needs) in [
        ("delete_editor_project", "project"),
        ("delete_editor_canvas", "canvas"),
        ("editor_seek", "at_ms"),
        ("editor_text", "text"),
        ("editor_tracks", "track"),
        ("editor_compose", "clip"),
        ("editor_words", "clip"),
    ] {
        assert!(required(tool).iter().any(|r| r == needs), "{tool} needs {needs}: {:?}", required(tool));
    }
    for t in editor_tools() {
        let name = t["name"].as_str().unwrap();
        let schema = &listed(name)["inputSchema"];
        let properties = schema["properties"].as_object().unwrap();
        for r in required(name) {
            assert!(properties.contains_key(&r), "{name}: {r} is required but not described");
        }
        // an action tool: the action required, and offered as exactly its actions
        let mut actions: Vec<&str> = t["actions"].as_object().unwrap().keys().map(String::as_str).collect();
        actions.sort();
        if !actions.is_empty() {
            assert!(required(name).iter().any(|r| r == "action"), "{name}: action required");
            let mut offered: Vec<&str> =
                properties["action"]["enum"].as_array().unwrap().iter().map(|v| v.as_str().unwrap()).collect();
            offered.sort();
            assert_eq!(offered, actions, "{name}");
        }
    }
}
