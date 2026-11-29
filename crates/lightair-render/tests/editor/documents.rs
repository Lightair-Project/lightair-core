//! Saved projects and newer Lightairs: what a newer version wrote comes back out as it was, and
//! a document of a newer format is never saved over.

use std::path::{Path, PathBuf};

use lightair_render::sequence::{PROJECT_VERSION, Project, TrackKind};
use serde_json::{Value, json};

use crate::{clip_on_new_track, medium, project};

fn file(ws: &Path, p: &Project) -> PathBuf {
    Project::dir(ws).join(format!("{}.json", p.id))
}

/// A saved project with a clip, its file changed by `edit` as a newer Lightair would write it.
fn saved(ws: &Path, edit: impl FnOnce(&mut Value)) -> Project {
    let mut p = project();
    let mut s = p.first_mut();
    let m = medium(&mut s, "/m/ff0000.solid");
    clip_on_new_track(&mut s, TrackKind::Video, m, 0, |_| {});
    p.save(ws).unwrap();
    let mut doc: Value = serde_json::from_slice(&std::fs::read(file(ws, &p)).unwrap()).unwrap();
    edit(&mut doc);
    std::fs::write(file(ws, &p), serde_json::to_vec(&doc).unwrap()).unwrap();
    p
}

/// Where a newer Lightair's fields go: the project, its canvas, the canvas's sequence, a
/// track, a clip, a medium.
const PATHS: [&str; 6] = [
    "",
    "/canvases/0",
    "/canvases/0/sequence",
    "/canvases/0/sequence/tracks/0",
    "/canvases/0/sequence/tracks/0/clips/0",
    "/media/0",
];

#[test]
fn fields_a_newer_lightair_wrote_come_back_out_after_a_load_and_a_save() {
    let ws = tempfile::tempdir().unwrap();
    let p = saved(ws.path(), |doc| {
        for (i, at) in PATHS.iter().enumerate() {
            let Some(Value::Object(o)) = doc.pointer_mut(at) else { panic!("{at} is in a project") };
            o.insert("from_the_future".into(), json!({ "level": i, "list": [1, 2, 3] }));
        }
    });
    let mut loaded = Project::load(ws.path(), p.id).unwrap();
    loaded.first_mut().tracks[0].clips[0].transform.x = 10.0;
    loaded.save(ws.path()).unwrap();
    let doc: Value = serde_json::from_slice(&std::fs::read(file(ws.path(), &p)).unwrap()).unwrap();
    for (i, at) in PATHS.iter().enumerate() {
        let kept = doc.pointer(&format!("{at}/from_the_future"));
        assert_eq!(kept, Some(&json!({ "level": i, "list": [1, 2, 3] })), "at '{at}'");
    }
}

#[test]
fn a_project_of_a_newer_format_is_never_saved_over_and_is_kept_as_a_copy() {
    let ws = tempfile::tempdir().unwrap();
    let p = saved(ws.path(), |doc| {
        doc["version"] = json!(PROJECT_VERSION + 1);
        doc["canvases"][0]["from_the_future"] = json!("kept");
    });
    let before = std::fs::read(file(ws.path(), &p)).unwrap();
    let mut newer = Project::load(ws.path(), p.id).unwrap();
    assert!(newer.is_newer());
    assert!(Project::list(ws.path())[0].newer, "the list says so");

    let refused = newer.save(ws.path()).unwrap_err();
    assert_eq!(refused.kind(), std::io::ErrorKind::PermissionDenied);
    assert_eq!(std::fs::read(file(ws.path(), &p)).unwrap(), before, "the newer file is untouched");

    let copy = newer.save_as_copy(ws.path()).unwrap();
    assert_ne!(copy, p.id);
    assert_eq!(std::fs::read(file(ws.path(), &p)).unwrap(), before, "still untouched");
    let saved = Project::load(ws.path(), copy).unwrap();
    assert!(!saved.is_newer());
    assert!(saved.name.ends_with("(copy)"), "{}", saved.name);
    let doc: Value = serde_json::from_slice(&std::fs::read(file(ws.path(), &saved)).unwrap()).unwrap();
    assert_eq!(doc["canvases"][0]["from_the_future"], json!("kept"), "what it didn't know, kept");
    assert_eq!(Project::list(ws.path()).len(), 2);
}
