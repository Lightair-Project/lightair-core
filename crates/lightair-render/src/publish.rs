//! Where a finished export goes after it's made (docs/plans/editor-connections.md): YouTube,
//! with what the video says. Kept with the canvas, as its export settings are.

use serde::{Deserialize, Serialize};

/// The YouTube upload of a canvas's export.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct YouTube {
    /// Uploaded once the export is made.
    #[serde(default)]
    pub on: bool,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub description: String,
    /// "private", "unlisted" or "public".
    #[serde(default = "private")]
    pub privacy: String,
    /// The playlist it's added to: (id, name).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub playlist: Option<(String, String)>,
    /// The thumbnail.
    #[serde(default)]
    pub thumbnail: Thumbnail,
    /// The markers as chapters, written below the description.
    #[serde(default = "yes")]
    pub chapters: bool,
}

impl Default for YouTube {
    fn default() -> Self {
        YouTube {
            on: false,
            title: String::new(),
            description: String::new(),
            privacy: private(),
            playlist: None,
            thumbnail: Thumbnail::Auto,
            chapters: true,
        }
    }
}

fn private() -> String {
    "private".into()
}

fn yes() -> bool {
    true
}

/// A video's thumbnail: YouTube's own pick, the frame at a time of the timeline, or a picture.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Thumbnail {
    #[default]
    Auto,
    /// The export's frame at this timeline time (ms).
    Frame(u64),
    File(std::path::PathBuf),
}
