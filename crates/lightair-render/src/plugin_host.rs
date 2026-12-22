//! Plugin effects (Audio Units, VST3) in the Editor's mix (docs/plans/live-editor-shared.md,
//! S11). lightair-core hosts no plugins: the app installs a loader ([`set_loader`]) that makes an
//! instance of the plugin an effect names (its "audio.plugin" settings: format, id, path, and the
//! state it was saved with), the same plugin host Live's mixer uses. Each mix track gets its own
//! instance, so the player, the meters and an export never share one.

use std::sync::{Arc, OnceLock};

use lightair_audio::dsp::Plugin;

/// The effect kind of a plugin insert, in Live's strips and the Editor's tracks alike.
pub const KIND: &str = "audio.plugin";

type Loader = dyn Fn(lightair_model::Id, &serde_json::Map<String, serde_json::Value>, u32, bool) -> Option<Arc<dyn Plugin>>
    + Send
    + Sync;

static LOADER: OnceLock<Box<Loader>> = OnceLock::new();

/// Installs how plugin effects get their instances: given the effect (its id and settings), the
/// mix's rate, and whether the mix is the one the player plays (its instance is the one the
/// plugin's own window shows), an instance ready to process (its state applied), or `None` (not
/// installed, failed). Called from any thread; may wait for the plugin to load.
pub fn set_loader(
    load: impl Fn(lightair_model::Id, &serde_json::Map<String, serde_json::Value>, u32, bool) -> Option<Arc<dyn Plugin>>
    + Send
    + Sync
    + 'static,
) {
    let _ = LOADER.set(Box::new(load));
}

/// An instance for a plugin effect (`None` without a loader, as in tests and the phone apps).
pub fn load(
    effect: lightair_model::Id,
    settings: &serde_json::Map<String, serde_json::Value>,
    rate: u32,
    played: bool,
) -> Option<Arc<dyn Plugin>> {
    LOADER.get()?(effect, settings, rate, played)
}
