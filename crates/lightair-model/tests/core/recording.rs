//! Which canvases Record records.

use lightair_model::{Canvas, RecordingSettings, Workspace};

#[test]
fn every_canvas_until_chosen_and_never_none() {
    let mut workspace = Workspace::new("Show");
    let landscape = workspace.primary_canvas().id;
    let vertical = Canvas::vertical();
    let vid = vertical.id;
    workspace.canvases.push(vertical);
    let fresh = RecordingSettings::default();
    assert_eq!(fresh.targets(&workspace), [landscape, vid], "every canvas by default");

    // An older workspace recorded one canvas: it still does.
    let older = RecordingSettings { canvas: Some(vid), ..RecordingSettings::default() };
    assert_eq!(older.targets(&workspace), [vid]);

    // Leaving canvases out, but never the last one.
    let only_vertical = fresh.with_canvas(&workspace, landscape, false);
    assert_eq!(only_vertical.targets(&workspace), [vid]);
    assert_eq!(only_vertical.with_canvas(&workspace, vid, false).targets(&workspace), [vid], "one stays");
    assert_eq!(only_vertical.with_canvas(&workspace, landscape, true).targets(&workspace), [landscape, vid]);

    // A removed canvas drops out.
    workspace.canvases.retain(|f| f.id != vid);
    assert_eq!(only_vertical.targets(&workspace), [landscape], "falls back to the primary");
}

#[test]
fn strips_saved_before_raw_recordings_and_bake_record_as_heard_and_tracks_go_into_raw_recordings() {
    use lightair_model::{AudioMix, Bus, Id, Track};
    // A track, a bus and a mix as they were saved before: one REC, no Bake.
    let strip = |v: serde_json::Value| {
        let mut v = v;
        let o = v.as_object_mut().unwrap();
        o.remove("record_raw");
        o.remove("bake");
        o.insert("record".into(), serde_json::json!(true));
        v
    };
    let track: Track =
        serde_json::from_value(strip(serde_json::to_value(Track::new("Mic", Id::new())).unwrap())).unwrap();
    let bus: Bus = serde_json::from_value(strip(serde_json::to_value(Bus::new("Guests")).unwrap())).unwrap();
    let mix: AudioMix = serde_json::from_value(strip(serde_json::to_value(AudioMix::new("VOD")).unwrap())).unwrap();
    assert!(track.record && bus.record && mix.record, "their REC in recordings is kept");
    assert!(track.record_raw, "a track goes into raw recordings");
    assert!(!bus.record_raw && !mix.record_raw, "a bus or a mix doesn't, unless asked");
    assert!(track.bake && bus.bake && mix.bake, "each records as heard, as before");
}
