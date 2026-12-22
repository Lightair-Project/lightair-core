//! Lightair's own kinds for what's captured from the machine (docs/plans/windows.md, "Portable
//! workspace kinds"). A workspace stores these, not a platform's capture ids, so it opens on
//! macOS and Windows alike; the app plays each with its platform's own capture. Kinds that are
//! the same on both platforms (colour, image, media, text, browser) keep OBS's source ids.
//!
//! Settings use the names below. Which display, window, app or device is machine-specific: on
//! another machine (or platform) it may not exist, and the Inspector asks for another.

use serde_json::{Map, Value, json};

use crate::Workspace;

/// A display, one window, one app's windows or a game. Settings: `mode` (0 display, 1 window,
/// 2 app, 3 game: Windows's game capture; elsewhere a window),
/// `display`, `window`, `app` (the platform's ids), `cursor` (bool, shown unless false).
pub const SCREEN: &str = "lightair_screen";
/// A camera or capture card. Settings: `device`, `height` (the short side asked for: 720, 1080,
/// 2160; absent for the camera's own best).
pub const CAMERA: &str = "lightair_camera";
/// A microphone through the OS. Settings: `device` ("default" for the system's).
pub const MIC: &str = "lightair_mic";
/// Everything the computer plays. Settings: `device` (output device; "default").
pub const DESKTOP_AUDIO: &str = "lightair_desktop_audio";
/// One app's sound. Settings: `app` (macOS: bundle id; Windows: OBS's window string).
pub const APP_AUDIO: &str = "lightair_app_audio";
/// A microphone or audio interface the audio engine captures itself (low latency; what the
/// mixer's "Audio input" adds). Settings: `device` (its name; "" for the system's default).
pub const AUDIO_DEVICE: &str = "lightair_audio_device";

/// A phone's camera, from Lightair on the phone.
pub const PHONE_CAMERA: &str = "lightair_phone_camera";
/// A stills camera's live view.
pub const DSLR: &str = "lightair_dslr";
/// A remote guest's camera.
pub const GUEST: &str = "lightair_guest";

/// A screen's setting: how often a raw take records it, frames a second (absent or 0: the canvas's
/// rate). Its capture runs at it while it's set, so a take starts at it.
pub const TAKE_FPS: &str = "take_fps";
/// A camera's setting: `false` for a raw take to leave its background blur or removal out (else
/// it's kept beside the camera's file, so the Editor can change it).
pub const TAKE_BACKGROUND: &str = "take_background";

/// OBS's sound-only source ids (sources made outside Lightair's kinds: older workspaces, OBS
/// imports).
const LIBOBS_AUDIO: [&str; 7] = [
    "coreaudio_input_capture",
    "coreaudio_output_capture",
    "sck_audio_capture",
    "wasapi_input_capture",
    "wasapi_output_capture",
    "wasapi_process_output_capture",
    "pulse_input_capture",
];

/// Screen modes (`mode`).
pub const DISPLAY: i64 = 0;
pub const WINDOW: i64 = 1;
pub const APP: i64 = 2;
pub const GAME: i64 = 3;

/// Every portable kind.
pub const ALL: [&str; 5] = [SCREEN, CAMERA, MIC, DESKTOP_AUDIO, APP_AUDIO];

/// Sound-only kinds.
pub fn is_audio(kind: &str) -> bool {
    matches!(kind, MIC | DESKTOP_AUDIO | APP_AUDIO | AUDIO_DEVICE) || LIBOBS_AUDIO.contains(&kind)
}

/// A screen capture (a display, window, app or game), by any of the ids it has had.
pub fn is_screen(kind: &str) -> bool {
    matches!(
        kind,
        SCREEN | "screen_capture" | "display_capture" | "monitor_capture" | "window_capture" | "game_capture"
    )
}

/// A camera, whatever it is: this machine's, a phone's, a stills camera's or a remote guest's.
pub fn is_camera(kind: &str) -> bool {
    matches!(kind, CAMERA | PHONE_CAMERA | DSLR | GUEST)
}

/// How often a raw take records the screen with these settings ([`TAKE_FPS`]); `None`: at the
/// canvas's rate.
pub fn take_fps(settings: &Value) -> Option<u32> {
    settings[TAKE_FPS].as_u64().map(|f| f.min(240) as u32).filter(|f| *f > 0)
}

/// Whether a raw take keeps the background of the camera with these settings
/// ([`TAKE_BACKGROUND`]).
pub fn take_background(settings: &Value) -> bool {
    settings[TAKE_BACKGROUND].as_bool().unwrap_or(true)
}

/// A microphone or audio interface, however it's captured.
pub fn is_mic(kind: &str) -> bool {
    matches!(kind, MIC | AUDIO_DEVICE)
}

/// The setting that names which display, window, app or device a source takes, if its kind has
/// one to choose.
pub fn device_key(kind: &str, settings: &Value) -> Option<&'static str> {
    match kind {
        SCREEN => Some(match settings["mode"].as_i64().unwrap_or(DISPLAY) {
            WINDOW | GAME => "window",
            APP => "app",
            _ => "display",
        }),
        CAMERA | MIC => Some("device"),
        _ => None,
    }
}

/// The portable kind and settings for an OBS capture source of either platform (workspaces from
/// before portable kinds, and OBS imports), or `None` for kinds that are already portable.
pub fn from_libobs(kind: &str, settings: &Value) -> Option<(&'static str, Value)> {
    /// Moves `from` to `to` (when present).
    fn take(rest: &mut Map<String, Value>, from: &str, to: &str) {
        if let Some(v) = rest.remove(from) {
            rest.insert(to.into(), v);
        }
    }
    let mut rest = settings.as_object().cloned().unwrap_or_default();
    let out = match kind {
        // macOS: ScreenCaptureKit
        "screen_capture" => {
            take(&mut rest, "type", "mode");
            take(&mut rest, "display_uuid", "display");
            take(&mut rest, "application", "app");
            take(&mut rest, "show_cursor", "cursor");
            SCREEN
        }
        // macOS's older captures, and Windows's
        "display_capture" => {
            rest.remove("display");
            rest.insert("mode".into(), json!(DISPLAY));
            take(&mut rest, "show_cursor", "cursor");
            SCREEN
        }
        "monitor_capture" => {
            rest.insert("mode".into(), json!(DISPLAY));
            take(&mut rest, "monitor_id", "display");
            take(&mut rest, "capture_cursor", "cursor");
            SCREEN
        }
        "window_capture" => {
            rest.insert("mode".into(), json!(WINDOW));
            take(&mut rest, "show_cursor", "cursor");
            SCREEN
        }
        "game_capture" => {
            rest.insert("mode".into(), json!(GAME));
            take(&mut rest, "capture_cursor", "cursor");
            SCREEN
        }
        "av_capture_input_v2" | "av_capture_input" | "macos-avcapture" | "macos-avcapture-fast" => CAMERA,
        "dshow_input" => {
            take(&mut rest, "video_device_id", "device");
            CAMERA
        }
        "coreaudio_input_capture" | "wasapi_input_capture" => {
            take(&mut rest, "device_id", "device");
            MIC
        }
        "coreaudio_output_capture" | "wasapi_output_capture" => {
            take(&mut rest, "device_id", "device");
            DESKTOP_AUDIO
        }
        "sck_audio_capture" => {
            let app = rest.remove("type").and_then(|t| t.as_i64()) == Some(1);
            take(&mut rest, "application", "app");
            if app { APP_AUDIO } else { DESKTOP_AUDIO }
        }
        "wasapi_process_output_capture" => {
            take(&mut rest, "window", "app");
            APP_AUDIO
        }
        _ => return None,
    };
    Some((out, Value::Object(rest)))
}

/// Converts a workspace's OBS capture sources to portable kinds. Returns whether any changed.
pub fn migrate(workspace: &mut Workspace) -> bool {
    let mut changed = false;
    for source in workspace.sources.values_mut() {
        if let Some((kind, settings)) = from_libobs(&source.kind, &source.settings) {
            let i = std::sync::Arc::make_mut(source);
            i.kind = kind.into();
            i.settings = settings;
            changed = true;
        }
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mac_and_windows_captures_become_portable() {
        let (k, s) =
            from_libobs("screen_capture", &json!({"type": 1, "window": 42, "show_cursor": false, "hide_obs": true}))
                .unwrap();
        assert_eq!(k, SCREEN);
        assert_eq!(s, json!({"mode": 1, "window": 42, "cursor": false, "hide_obs": true}));
        assert_eq!(device_key(k, &s), Some("window"));

        let (k, s) = from_libobs("monitor_capture", &json!({"monitor_id": "\\\\?\\DISPLAY#1"})).unwrap();
        assert_eq!((k, &s["mode"], &s["display"]), (SCREEN, &json!(0), &json!("\\\\?\\DISPLAY#1")));

        let (k, s) =
            from_libobs("sck_audio_capture", &json!({"type": 1, "application": "com.spotify.client"})).unwrap();
        assert_eq!((k, s), (APP_AUDIO, json!({"app": "com.spotify.client"})));
        let (k, s) = from_libobs("sck_audio_capture", &json!({"type": 0})).unwrap();
        assert_eq!((k, s), (DESKTOP_AUDIO, json!({})));

        let (k, s) = from_libobs("dshow_input", &json!({"video_device_id": "Cam:\\\\?\\usb"})).unwrap();
        assert_eq!((k, &s["device"]), (CAMERA, &json!("Cam:\\\\?\\usb")));
        let (k, s) = from_libobs("coreaudio_input_capture", &json!({"device_id": "default"})).unwrap();
        assert_eq!((k, s), (MIC, json!({"device": "default"})));

        // already portable, or the same on both platforms
        assert!(from_libobs(SCREEN, &json!({})).is_none());
        assert!(from_libobs("color_source_v3", &json!({})).is_none());
    }
}
