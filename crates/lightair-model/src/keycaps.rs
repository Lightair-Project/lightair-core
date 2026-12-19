//! How the keys you press are drawn over a screen recording (docs/plans/keycaps.md): the same
//! settings live (a scene's screen look) and in the Editor (a take's look).

use serde::{Deserialize, Serialize};

/// Which keys are shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeyWhich {
    /// Keys held with ⌘, ⌃ or ⌥, and Return, Esc, Tab, the arrows, function and page keys.
    #[default]
    Shortcuts,
    /// Those, and typed letters, grouped into words.
    All,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeyStyle {
    #[default]
    Dark,
    Light,
    Outline,
    Plain,
}

/// Where the keys sit over the picture.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeyPosition {
    TopLeft,
    TopCentre,
    TopRight,
    BottomLeft,
    #[default]
    BottomCentre,
    BottomRight,
}

impl KeyPosition {
    pub const ALL: [KeyPosition; 6] = [
        KeyPosition::TopLeft,
        KeyPosition::TopCentre,
        KeyPosition::TopRight,
        KeyPosition::BottomLeft,
        KeyPosition::BottomCentre,
        KeyPosition::BottomRight,
    ];
}

/// The keys' look. Off by default; never shows plain typing unless `which` is [`KeyWhich::All`].
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Keycaps {
    pub on: bool,
    pub which: KeyWhich,
    pub style: KeyStyle,
    pub position: KeyPosition,
    /// 0.5–2: the caps' size, 1 being 4.5 % of the picture's height.
    pub size: f32,
    /// How long a key stays after you let go (ms).
    pub stay_ms: u32,
}

impl Default for Keycaps {
    fn default() -> Self {
        Keycaps {
            on: false,
            which: KeyWhich::Shortcuts,
            style: KeyStyle::Dark,
            position: KeyPosition::BottomCentre,
            size: 1.0,
            stay_ms: 1200,
        }
    }
}
