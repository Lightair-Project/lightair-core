//! The Editor's model and Lightair's offline renderer (docs/plans/screen-studio.md, 4.2 and 4.3).
//!
//! Live compositing draws the show as it happens, so it can't seek or render faster than real
//! time, deterministically. This crate turns a take or a recording, plus an edit, into frames
//! and a finished file:
//!
//! - [`edit`]: the edit document (`edit.json` beside the take): cuts, speed, zooms, the look.
//! - [`timeline`]: output time ↔ source time through cuts and speed; [`timecode`]: a canvas's
//!   frames on the timeline (exact at 23.976, 29.97, 59.94) and its timecode.
//! - [`compose`]: one frame on the GPU; [`media`]: reading media (Lightair's own reader);
//!   [`export`]: both, for a take's preview; [`seqrender`]: a sequence drawn and exported.
//! - [`zoom`]: automatic zooms from the take's clicks and typing, and the camera that follows
//!   them (springs, evaluated deterministically).
//! - [`variables`]: a project's variables filled into its clips (bindings, `{{ name }}` in
//!   text); [`FrameSource`]: web compositions' pictures, from the desktop's browser.

pub mod analysis;
#[cfg(target_os = "android")]
pub mod android;
pub mod cam_background;
pub mod clicks;
pub mod compose;
pub mod convert;
pub mod covers;
pub mod dub;
pub mod duck;
pub use compose::{SharedGpu, set_backends, shared_gpu};
pub mod edit;
pub mod export;
#[cfg(feature = "export")]
pub mod export_sink;
pub mod exporter;
pub mod face_blur;
pub mod feeds;
pub mod frames;
pub mod fx;
pub mod generate;
pub mod grade;
pub mod guests;
pub mod highlight;
pub mod keycaps;
pub mod keys;
pub mod looks;
pub mod loudness;
pub mod loupe_glass;
pub mod mask;
pub mod matte;
pub mod media;
pub mod media_facts;
mod mip;
pub mod mix;
pub mod moments;
pub mod motion;
pub mod motion_blur;
pub mod multicam;
pub mod native;
pub mod plugin_host;
pub mod pointer;
#[cfg(feature = "export")]
pub mod proxy;
pub mod publish;
pub mod raw_layout;
pub mod reframe;
pub mod scene;
pub mod scene_clips;
pub mod scopes;
pub mod screen_draw;
pub mod screen_zoom;
pub mod seqrender;
pub mod studio_grade;
pub use seqrender::{FrameRequest, FrameSource};
pub mod morph;
pub mod scenes;
pub mod sequence;
pub mod shapes;
pub mod shrink;
pub mod slots;
pub mod sound;
pub mod speaker;
pub mod speech;
pub mod speedup;
pub mod splice;
pub mod stabilise;
pub mod start_timecode;
pub mod subtitles;
#[cfg(target_os = "macos")]
pub mod surface;
pub mod take_screen;
#[cfg(any(target_os = "macos", target_os = "ios"))]
pub mod texture;
#[cfg(windows)]
pub mod texture_win;
pub mod thumbs;
pub mod timecode;
pub mod timeline;
pub mod to_yuv;
pub mod tracking;
pub mod transitions;
pub mod unreadable;
pub mod variables;
pub mod versions;
// Android's zero-copy import's shaders (built everywhere but iOS, where nothing imports buffers: the
// engine's tests check them on the desktop)
#[cfg(not(target_os = "ios"))]
pub mod ycbcr_spirv;
pub mod zoom;
