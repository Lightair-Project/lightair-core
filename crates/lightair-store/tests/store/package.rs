use std::io::Write;

use lightair_model::{Command, Layout, Object, Scene, Source, Workspace};
use lightair_store::{Package, StoreError, load_snapshot, save};
use serde_json::json;

fn sample() -> (Workspace, Vec<Command>) {
    let workspace = Workspace::new("Show");
    let canvas = workspace.primary_canvas().id;
    let cam = Source::new("Camera", lightair_model::kinds::CAMERA, json!({"device": "abc"}));
    let scene = Scene::new("Main");
    let object = Object::new("Camera", cam.id, [(canvas, Layout::boxed(0.0, 0.0, 1920.0, 1080.0))]);
    let cmds = [Command::AddSource { source: cam }, Command::AddObject { scene: scene.id, object, index: None }];
    let mut cmds_full = vec![Command::AddScene { scene, index: None }];
    cmds_full.splice(0..0, cmds[..1].to_vec());
    cmds_full.push(cmds[1].clone());
    (workspace, cmds_full)
}

#[test]
fn save_and_load_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let (mut workspace, cmds) = sample();
    for c in &cmds {
        c.apply(&mut workspace).unwrap();
    }
    save(dir.path(), &workspace).unwrap();
    assert_eq!(load_snapshot(dir.path()).unwrap(), workspace);
}

#[test]
fn journal_replays_after_a_crash() {
    let dir = tempfile::tempdir().unwrap();
    let (initial, cmds) = sample();
    let mut expected = initial.clone();
    {
        let mut opened = Package::open(dir.path(), || initial.clone()).unwrap();
        for c in &cmds {
            c.apply(&mut opened.workspace).unwrap();
            c.apply(&mut expected).unwrap();
            opened.package.record(c).unwrap();
        }
        opened.package.flush().unwrap();
        // Simulate a crash mid-write: a torn final line.
        let mut log = std::fs::OpenOptions::new().append(true).open(dir.path().join("journal/current.log")).unwrap();
        log.write_all(b"{\"RenameScene\":{\"scene\"").unwrap();
        // No compaction: the process "dies" here.
    }
    let reopened = Package::open(dir.path(), || unreachable!("package exists")).unwrap();
    assert_eq!(reopened.recovered, 3);
    assert_eq!(reopened.workspace, expected);
    // Recovery compacts, so a second open replays nothing.
    drop(reopened);
    let again = Package::open(dir.path(), || unreachable!()).unwrap();
    assert_eq!(again.recovered, 0);
    assert_eq!(again.workspace, expected);
}

#[test]
fn removed_scenes_lose_their_files() {
    let dir = tempfile::tempdir().unwrap();
    let (mut workspace, cmds) = sample();
    for c in &cmds {
        c.apply(&mut workspace).unwrap();
    }
    save(dir.path(), &workspace).unwrap();
    let id = workspace.scenes[0].id;
    Command::RemoveScene { scene: id }.apply(&mut workspace).unwrap();
    save(dir.path(), &workspace).unwrap();
    assert_eq!(dir.path().join("scenes").read_dir().unwrap().count(), 0);
}

#[test]
fn newer_formats_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    let (workspace, _) = sample();
    save(dir.path(), &workspace).unwrap();
    let path = dir.path().join("workspace.json");
    let mut manifest: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    manifest["formatVersion"] = 99.into();
    std::fs::write(&path, serde_json::to_vec(&manifest).unwrap()).unwrap();
    assert!(matches!(load_snapshot(dir.path()), Err(StoreError::TooNew { found: 99 })));
}

#[test]
fn a_format_1_workspace_opens_with_portable_kinds_and_is_saved_upgraded() {
    let dir = tempfile::tempdir().unwrap();
    let mut workspace = Workspace::new("Old");
    let screen =
        Source::new("Display", "screen_capture", json!({"type": 0, "display_uuid": "U", "show_cursor": false}));
    let mic = Source::new("Mic", "coreaudio_input_capture", json!({"device_id": "default"}));
    for source in [screen, mic] {
        Command::AddSource { source }.apply(&mut workspace).unwrap();
    }
    save(dir.path(), &workspace).unwrap();
    // as a canvas-1 Lightair wrote it
    let manifest = dir.path().join("workspace.json");
    let mut m: serde_json::Value = serde_json::from_slice(&std::fs::read(&manifest).unwrap()).unwrap();
    m["formatVersion"] = 1.into();
    std::fs::write(&manifest, serde_json::to_vec(&m).unwrap()).unwrap();

    let opened = Package::open(dir.path(), || Workspace::new("unused")).unwrap();
    let by_name = |p: &Workspace, n: &str| p.sources.values().find(|i| i.name == n).unwrap().as_ref().clone();
    let d = by_name(&opened.workspace, "Display");
    assert_eq!(d.kind, lightair_model::kinds::SCREEN);
    assert_eq!(d.settings, json!({"mode": 0, "display": "U", "cursor": false}));
    assert_eq!(by_name(&opened.workspace, "Mic").settings, json!({"device": "default"}));
    // saved in the new canvas: the files say so too
    let m: serde_json::Value = serde_json::from_slice(&std::fs::read(&manifest).unwrap()).unwrap();
    assert_eq!(m["formatVersion"], lightair_store::FORMAT_VERSION);
    assert_eq!(by_name(&load_snapshot(dir.path()).unwrap(), "Mic").kind, lightair_model::kinds::MIC);
}

#[test]
fn a_format_2_workspace_opens_with_the_same_colours_as_hex() {
    let dir = tempfile::tempdir().unwrap();
    let mut workspace = Workspace::new("Old");
    let canvas = workspace.primary_canvas().id;
    let mut fill = Source::new("Fill", "color_source_v3", json!({"color": "#33669980", "width": 64}));
    fill.effects.push(lightair_model::Effect::new("Mono", "fx.mono", json!({"tint_color": "#FF8000", "tint": 0.5})));
    let text = Source::new("Title", "text_ft2_source_v2", json!({"text": "Hi", "color1": "#112233"}));
    let mut layout = Layout::boxed(0.0, 0.0, 100.0, 100.0);
    let mut shape = lightair_model::Shape::new(lightair_model::ShapeKind::Rounded);
    shape.border_color = lightair_model::Colour::rgb(0x0000FF);
    layout.shape = Some(shape);
    let scene = Scene::new("Main");
    let mut object = Object::new("Fill", fill.id, [(canvas, layout)]);
    object.screen = Some(lightair_model::ScreenZoomPointer {
        pointer_color: lightair_model::Colour::rgb(0xFF9000),
        ..Default::default()
    });
    let (fill_id, scene_id) = (fill.id, scene.id);
    for c in [
        Command::AddSource { source: fill },
        Command::AddSource { source: text },
        Command::AddScene { scene, index: None },
        Command::AddObject { scene: scene_id, object, index: None },
    ] {
        c.apply(&mut workspace).unwrap();
    }
    save(dir.path(), &workspace).unwrap();

    // as a format-2 Lightair wrote it: every colour a 0xAABBGGRR number
    let edit = |file: &str, change: &dyn Fn(&mut serde_json::Value)| {
        let path = dir.path().join(file);
        let mut v: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        change(&mut v);
        std::fs::write(&path, serde_json::to_vec(&v).unwrap()).unwrap();
    };
    edit("workspace.json", &|m| m["formatVersion"] = 2.into());
    edit("sources.json", &|sources| {
        for s in sources.as_array_mut().unwrap() {
            if s["name"] == "Fill" {
                s["settings"]["color"] = 0x80996633u32.into();
                s["effects"][0]["settings"]["tint_color"] = 0xFF0080FFu32.into();
            } else {
                s["settings"]["color1"] = 0xFF332211u32.into();
            }
        }
    });
    edit(&format!("scenes/{scene_id}.json"), &|s| {
        s["objects"][0]["layouts"][canvas.to_string()]["shape"]["border_color"] = 0xFFFF0000u32.into();
        s["objects"][0]["screen"]["pointer_color"] = 0xFF0090FFu32.into();
    });

    let opened = Package::open(dir.path(), || unreachable!("package exists")).unwrap();
    assert_eq!(opened.workspace, workspace);
    // and saved that way: the file has hex
    let sources: serde_json::Value =
        serde_json::from_slice(&std::fs::read(dir.path().join("sources.json")).unwrap()).unwrap();
    let saved = sources.as_array().unwrap().iter().find(|s| s["id"] == json!(fill_id)).unwrap();
    assert_eq!(saved["settings"]["color"], "#33669980", "{saved}");
}

#[test]
fn a_workspace_saved_as_a_project_opens_and_is_renamed() {
    let dir = tempfile::tempdir().unwrap();
    let (mut workspace, cmds) = sample();
    for c in &cmds {
        c.apply(&mut workspace).unwrap();
    }
    save(dir.path(), &workspace).unwrap();
    // as Lightair saved it before workspaces were called workspaces
    std::fs::rename(dir.path().join("workspace.json"), dir.path().join("project.json")).unwrap();
    assert!(lightair_store::is_workspace(dir.path()));
    assert_eq!(load_snapshot(dir.path()).unwrap(), workspace);
    assert!(dir.path().join("workspace.json").exists() && !dir.path().join("project.json").exists());
}

/// Compaction writes on the package's own thread; commands recorded meanwhile go to the next
/// journal and aren't lost.
#[test]
fn compaction_in_the_background_keeps_what_comes_meanwhile() {
    let dir = tempfile::tempdir().unwrap();
    let (initial, cmds) = sample();
    let mut expected = initial.clone();
    {
        let mut opened = Package::open(dir.path(), || initial.clone()).unwrap();
        let (first, rest) = cmds.split_at(1);
        for c in first {
            c.apply(&mut expected).unwrap();
            opened.package.record(c).unwrap();
        }
        opened.package.compact(&expected).unwrap();
        // recorded while the snapshot may still be being written
        for c in rest {
            c.apply(&mut expected).unwrap();
            opened.package.record(c).unwrap();
        }
        opened.package.flush().unwrap();
        opened.package.wait();
        assert_eq!(load_snapshot(dir.path()).unwrap().sources.len(), 1, "the snapshot has the first command");
    }
    let reopened = Package::open(dir.path(), || unreachable!()).unwrap();
    assert_eq!(reopened.recovered, 2, "the rest come from the journal");
    assert_eq!(reopened.workspace, expected);
}

/// A crash before a compaction's snapshot was written: the rotated journal is replayed, then
/// the current one.
#[test]
fn a_rotated_journal_not_yet_saved_is_replayed() {
    let dir = tempfile::tempdir().unwrap();
    let (initial, cmds) = sample();
    let mut expected = initial.clone();
    {
        let mut opened = Package::open(dir.path(), || initial.clone()).unwrap();
        for c in &cmds {
            c.apply(&mut expected).unwrap();
            opened.package.record(c).unwrap();
        }
        opened.package.flush().unwrap();
        opened.package.wait();
    }
    // as the writer would have left it, had the app died before the snapshot: the first two
    // commands in a rotated journal, the last in the current one
    let journal = dir.path().join("journal");
    let text = std::fs::read_to_string(journal.join("current.log")).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    std::fs::write(
        journal.join("1.log"),
        format!(
            "{}
{}
",
            lines[0], lines[1]
        ),
    )
    .unwrap();
    std::fs::write(
        journal.join("current.log"),
        format!(
            "{}
",
            lines[2]
        ),
    )
    .unwrap();
    let reopened = Package::open(dir.path(), || unreachable!()).unwrap();
    assert_eq!(reopened.recovered, 3);
    assert_eq!(reopened.workspace, expected);
    drop(reopened);
    assert!(!journal.join("1.log").exists(), "saved, then deleted");
    assert_eq!(Package::open(dir.path(), || unreachable!()).unwrap().recovered, 0);
}

/// A crash after a compaction's snapshot but before its journal was deleted: not replayed
/// again (the manifest says the snapshot has it).
#[test]
fn a_rotated_journal_already_saved_is_not_replayed() {
    let dir = tempfile::tempdir().unwrap();
    let (initial, cmds) = sample();
    let mut expected = initial.clone();
    {
        let mut opened = Package::open(dir.path(), || initial.clone()).unwrap();
        for c in &cmds {
            c.apply(&mut expected).unwrap();
            opened.package.record(c).unwrap();
        }
        let journal = dir.path().join("journal");
        let text = std::fs::read_to_string(journal.join("current.log")).unwrap();
        opened.package.compact(&expected).unwrap();
        opened.package.wait();
        // the deleted journal back, as if the delete never happened
        std::fs::write(journal.join("1.log"), text).unwrap();
    }
    let reopened = Package::open(dir.path(), || unreachable!()).unwrap();
    assert_eq!(reopened.recovered, 0);
    assert_eq!(reopened.workspace, expected);
}

/// In format 3 a scene had one look for all its screens, which also said how often a raw take records them
/// and whether it keeps its cameras' backgrounds; a change not yet compacted is in the journal.
#[test]
fn a_format_3_workspace_opens_with_its_scenes_look_on_each_of_its_screens() {
    use lightair_model::kinds;
    let dir = tempfile::tempdir().unwrap();
    let mut workspace = Workspace::new("Old");
    let canvas = workspace.primary_canvas().id;
    let sources = [("Display", kinds::SCREEN), ("Window", kinds::SCREEN), ("Camera", kinds::CAMERA)]
        .map(|(name, kind)| Source::new(name, kind, json!({})));
    let mut scene = Scene::new("Main");
    let id = scene.id;
    for s in sources {
        scene.objects.push(Object::new(s.name.clone(), s.id, [(canvas, Layout::boxed(0.0, 0.0, 640.0, 360.0))]));
        Command::AddSource { source: s }.apply(&mut workspace).unwrap();
    }
    Command::AddScene { scene, index: None }.apply(&mut workspace).unwrap();
    save(dir.path(), &workspace).unwrap();
    // as a format-3 Lightair wrote it
    let edit = |file: String, change: &dyn Fn(&mut serde_json::Value)| {
        let path = dir.path().join(file);
        let mut v: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        change(&mut v);
        std::fs::write(&path, serde_json::to_vec(&v).unwrap()).unwrap();
    };
    let look = |scale: f32| json!({"zoom": 1, "zoom_scale": scale, "record_fps": 120, "camera_background": false});
    edit("workspace.json".into(), &|m| m["formatVersion"] = 3.into());
    edit(format!("scenes/{id}.json"), &|s| s["screen"] = look(3.0));
    std::fs::create_dir_all(dir.path().join("journal")).unwrap();
    let command = json!({"SetScreenZoomPointer": {"scene": id, "screen": look(2.5)}});
    std::fs::write(dir.path().join("journal/current.log"), format!("{command}\n")).unwrap();

    drop(Package::open(dir.path(), || unreachable!("package exists")).unwrap());
    // (and it was saved so)
    let ws = load_snapshot(dir.path()).unwrap();
    let source = |name: &str| ws.sources.values().find(|s| s.name == name).unwrap();
    for o in &ws.scene(id).unwrap().objects {
        let scale = o.screen.as_ref().map(|s| (s.zoom, s.zoom_scale));
        assert_eq!(scale, (o.name != "Camera").then_some((1, 2.5)), "{}", o.name);
    }
    assert_eq!(["Display", "Window"].map(|n| kinds::take_fps(&source(n).settings)), [Some(120); 2]);
    assert!(!kinds::take_background(&source("Camera").settings));
}
