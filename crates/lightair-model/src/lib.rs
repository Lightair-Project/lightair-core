//! Lightair's document model. Pure: no I/O.

pub mod catalog;
pub mod clipboard;
pub mod colour;
pub mod command;
pub mod command_list;
pub mod diff;
pub mod document;
pub mod hierarchy;
pub mod kinds;
pub mod model;
pub mod nested;
pub mod screen_layouts;
pub mod templates;

pub use clipboard::{Clip, SceneAsset};
pub use colour::Colour;
pub use command::{Command, CommandError};
pub use diff::{ObjectPatch, Patch, diff, diff_objects};
pub use document::{Change, Document};
pub use hierarchy::Frame;
pub use model::{
    default_quick_transitions,
    AccountKey, AudioMix, AudioSetup, Bus, Canvas, ClipSettings, Crop, Destination, Direction, Dns, Effect,
    EncoderAdvanced, Encoding, ProResFlavour, RateControl, VideoProfile,
    EnhancedBroadcasting, Fit, Id, IpFamily, Layout, MASTER_ID, Master, MixerStrip, MultitrackFormat, MultitrackPoint,
    NetworkOptions, Object, OutputSettings, Pad, PtzCamera, Reconnect, RecordingSettings, Route, Scene,
    ScreenZoomPointer, Segment, Send, Shape, ShapeKind, Show, Source, Stinger, StreamDelay, StreamOptions, TalkMode, Track,
    TrackChannels, TransitionKind, TransitionSettings, VideoEncoder, VirtualCameraSettings, Workspace,
};

/// `name` made safe for a file name (a canvas, track or workspace name in a file's name): the
/// characters macOS and Windows don't allow become "-".
pub fn file_safe(name: &str) -> String {
    name.chars().map(|c| if "/\\:*?\"<>|".contains(c) || c.is_control() { '-' } else { c }).collect()
}
