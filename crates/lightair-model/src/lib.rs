//! Lightair's document model. Pure: no I/O.

pub mod catalog;
pub mod click_sound;
pub mod clipboard;
pub mod colour;
pub mod command;
pub mod command_list;
pub mod diff;
pub mod document;
pub mod hierarchy;
pub mod keycaps;
pub mod kinds;
pub mod model;
pub mod nested;
pub mod old_looks;
pub mod screen_layouts;
pub mod secrets;
pub mod templates;
pub mod transition_look;

pub use click_sound::{ClickKind, ClickSound};
pub use clipboard::{Clip, SceneAsset};
pub use colour::Colour;
pub use command::{Command, CommandError};
pub use diff::{ObjectPatch, Patch, diff, diff_objects};
pub use document::{Change, Document};
pub use hierarchy::Frame;
pub use keycaps::{KeyPosition, KeyStyle, KeyWhich, Keycaps};
pub use model::{
    AccountKey, AudioMix, AudioSetup, Backup, Bus, Canvas, CanvasColour, ClipSettings, ColourMatrix, ColourRange,
    ColourSpace, Crop, Destination, Direction, Dns, DynamicRange, Effect, EncoderAdvanced, Encoding,
    EnhancedBroadcasting, Fit, Id, IpFamily, Layout, MASTER_ID, Master, MixerStrip, MultitrackFormat, NetworkOptions,
    Object, OutputSettings, Pad, ProResFlavour, PtzCamera, RateControl, Reconnect, RecordingSettings, Route, Scene,
    ScreenZoomPointer, Segment, Send, Shape, ShapeKind, Show, Source, SrtListen, Stinger, StreamDelay, StreamOptions,
    TalkMode, Track, TrackChannels, TransitionKind, TransitionSettings, VideoEncoder, VideoProfile,
    VirtualCameraSettings, Workspace, default_quick_transitions,
};
pub use transition_look::TransitionLook;

/// `name` made safe for a file name (a canvas, track or workspace name in a file's name): the
/// characters macOS and Windows don't allow become "-".
pub fn file_safe(name: &str) -> String {
    name.chars().map(|c| if "/\\:*?\"<>|".contains(c) || c.is_control() { '-' } else { c }).collect()
}
