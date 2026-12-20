//! The click sound of a screen recording: a soft sound at each mouse click, the same settings
//! live (a scene's screen look) and in the Editor (a take's look). The sounds are made from the
//! take's click log when it plays or exports; nothing is written into the take's files.

use serde::{Deserialize, Serialize};

/// Which sound plays at a click.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClickKind {
    /// A low, rounded thump.
    #[default]
    Soft,
    /// A short, dry tick.
    Tick,
    /// A mechanical key: a click and its release.
    Key,
    /// A bubble that pops.
    Pop,
}

impl ClickKind {
    pub const ALL: [ClickKind; 4] = [ClickKind::Soft, ClickKind::Tick, ClickKind::Key, ClickKind::Pop];

    pub fn name(self) -> &'static str {
        match self {
            ClickKind::Soft => "Soft",
            ClickKind::Tick => "Tick",
            ClickKind::Key => "Key",
            ClickKind::Pop => "Pop",
        }
    }
}

/// Click sounds: off by default.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ClickSound {
    pub on: bool,
    pub kind: ClickKind,
    /// 0–1.
    pub volume: f32,
}

impl Default for ClickSound {
    fn default() -> Self {
        ClickSound { on: false, kind: ClickKind::Soft, volume: 0.35 }
    }
}
