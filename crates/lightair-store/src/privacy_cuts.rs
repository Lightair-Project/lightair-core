//! A raw recording's privacy cuts (`privacy.json` in its folder): when what was sent out was cut
//! to black or to a slate while the take went on recording the real picture underneath. The Editor
//! opens each as a clip over everything (`lightair_render::covers`), so nothing is lost and
//! nothing private shows until that clip is taken away.
//!
//! - Written the moment a cut begins or ends, not when the take stops: a take cut short still says
//!   what was covered. A cut with no end lasts to the take's end, and a file that can't be read
//!   covers all of it.
//! - Times are on the take's files' clock (its pauses left out).
//! - A slate (a scene sent in the picture's place) is kept as a timeline of its own
//!   ([`SLATE_FILE`], as [`crate::raw_timeline`] keeps the show), noted only while it's sent: its
//!   pictures, text and colours as their definitions, what moves in it from its own file.

use std::path::{Path, PathBuf};

use lightair_model::{Id, Workspace};
use serde::{Deserialize, Serialize};

use crate::raw_timeline::{Timeline, TimelineRecorder};

pub const FILE: &str = "privacy.json";
/// The slates sent during the cuts, as they were.
pub const SLATE_FILE: &str = "slate.json";

/// A stretch the cut was on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cut {
    pub from_ms: u64,
    /// `None`: to the take's end.
    #[serde(default)]
    pub to_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Cuts {
    pub cuts: Vec<Cut>,
}

impl Cuts {
    /// A take's cuts (none: it had none). One that can't be read covers the whole take.
    pub fn read(folder: &Path) -> Cuts {
        match std::fs::read(folder.join(FILE)) {
            Ok(b) => serde_json::from_slice(&b).unwrap_or_else(|_| Cuts::all()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Cuts::default(),
            Err(_) => Cuts::all(),
        }
    }

    fn all() -> Cuts {
        Cuts { cuts: vec![Cut { from_ms: 0, to_ms: None }] }
    }

    fn write(&self, folder: &Path) -> std::io::Result<()> {
        // (whole or not at all: the file is read as it is if the app stops here)
        let part = folder.join(format!("{FILE}.part"));
        std::fs::write(&part, serde_json::to_vec_pretty(self).map_err(std::io::Error::other)?)?;
        std::fs::rename(part, folder.join(FILE))
    }
}

/// `ws` with `slate` in the place of everything on air: what's sent while a cut shows it.
fn sending(ws: &Workspace, slate: Option<Id>) -> Workspace {
    let mut ws = ws.clone();
    ws.program = slate.filter(|s| ws.scene(*s).is_some());
    ws.show.overlays = Vec::new();
    ws
}

/// Records a take's cuts as they go.
pub struct CutsRecorder {
    folder: PathBuf,
    cuts: Cuts,
    /// The slate being sent.
    slate: Option<Id>,
    /// The slates sent so far (made with the first).
    timeline: Option<TimelineRecorder>,
    /// The widgets kept as data, for the slates' timeline too.
    data: Vec<(Id, String, serde_json::Value)>,
}

impl CutsRecorder {
    pub fn new(folder: &Path) -> CutsRecorder {
        CutsRecorder {
            folder: folder.to_path_buf(),
            cuts: Cuts::default(),
            slate: None,
            timeline: None,
            data: Vec::new(),
        }
    }

    /// Whether a cut is on.
    pub fn on(&self) -> bool {
        self.cuts.cuts.last().is_some_and(|c| c.to_ms.is_none())
    }

    /// The cut as it is at `at_ms`: off (`None`), or on, sending black or a slate.
    pub fn note(&mut self, cut: Option<Option<Id>>, ws: &Workspace, at_ms: u64) -> std::io::Result<()> {
        let was = self.on();
        match cut {
            Some(_) if !was => self.cuts.cuts.push(Cut { from_ms: at_ms, to_ms: None }),
            None if was => {
                if let Some(c) = self.cuts.cuts.last_mut() {
                    c.to_ms = Some(at_ms.max(c.from_ms));
                }
            }
            _ => {}
        }
        let written = if was != self.on() { self.cuts.write(&self.folder) } else { Ok(()) };
        self.note_slate(cut.flatten(), ws, at_ms);
        written
    }

    fn note_slate(&mut self, slate: Option<Id>, ws: &Workspace, at_ms: u64) {
        if slate.is_none() && self.slate.is_none() {
            return;
        }
        let timeline = self.timeline.get_or_insert_with(|| {
            let mut t = TimelineRecorder::beside(&sending(ws, None), &self.folder, SLATE_FILE, "slate");
            for (source, folder, effects) in &self.data {
                t.kept_as_data(*source, folder.clone(), effects.clone());
            }
            t
        });
        // (another slate comes at once, with no transition: the last one goes first)
        if slate != self.slate {
            timeline.note(&sending(ws, None), at_ms);
        }
        if slate.is_some() {
            timeline.note(&sending(ws, slate), at_ms);
        }
        self.slate = slate;
    }

    /// The document changed: the slate being sent as it is now.
    pub fn changed(&mut self, ws: &Workspace, at_ms: u64) {
        self.note_slate(self.slate, ws, at_ms);
    }

    /// What the slate `slate` shows in `ws`, with its objects' names.
    pub fn showing(ws: &Workspace, slate: Id) -> Vec<(std::sync::Arc<lightair_model::Source>, String)> {
        crate::raw_timeline::showing(&sending(ws, Some(slate)))
    }

    /// The slate being sent.
    pub fn slate(&self) -> Option<Id> {
        self.slate
    }

    /// As [`TimelineRecorder::kept_as_data`], for the slates.
    pub fn kept_as_data(&mut self, source: Id, folder: String, effects: serde_json::Value) {
        self.data.retain(|d| d.0 != source);
        self.data.push((source, folder.clone(), effects.clone()));
        if let Some(t) = &mut self.timeline {
            t.kept_as_data(source, folder, effects);
        }
    }

    /// As [`TimelineRecorder::kept_as_picture`], for the slates.
    pub fn kept_as_picture(&mut self, source: Id, name: String, why: String) {
        self.data.retain(|d| d.0 != source);
        if let Some(t) = &mut self.timeline {
            t.kept_as_picture(source, name, why);
        }
    }

    /// As [`TimelineRecorder::recorded_showing`], of the slate being sent.
    pub fn recorded_showing(&self) -> Vec<(Id, String, (u32, u32))> {
        self.timeline.as_ref().map(TimelineRecorder::recorded_showing).unwrap_or_default()
    }

    /// The take ended at `end_ms`.
    pub fn finish(mut self, end_ms: u64) -> std::io::Result<()> {
        if let Some(t) = self.timeline.take() {
            t.finish(end_ms);
        }
        if self.cuts.cuts.is_empty() {
            return Ok(());
        }
        if let Some(c) = self.cuts.cuts.last_mut().filter(|c| c.to_ms.is_none()) {
            c.to_ms = Some(end_ms.max(c.from_ms));
        }
        self.cuts.write(&self.folder)
    }
}

/// The slates sent during a take's cuts, on its clock.
pub fn slates(folder: &Path) -> Option<Timeline> {
    serde_json::from_slice(&std::fs::read(folder.join(SLATE_FILE)).ok()?).ok()
}
