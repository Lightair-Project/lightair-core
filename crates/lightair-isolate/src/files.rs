//! The model files: where they come from (a pinned revision) and how to check them.

use std::path::{Path, PathBuf};

pub struct ModelFile {
    /// What the person sees.
    pub name: &'static str,
    pub file: &'static str,
    pub url: &'static str,
    pub sha256: &'static str,
    pub bytes: u64,
}

/// For recordings (the Editor's voice clean-up).
pub const OFFLINE: ModelFile = ModelFile {
    name: "Voice isolation for recordings",
    file: "denoiser.safetensors",
    url: "https://huggingface.co/inworld/voice-isolator/resolve/9b0285b3fe8403aa8e2f1dbb2165a80a4294c970/denoiser.safetensors",
    sha256: "647335a6aeb4dc706b895532c209d51e0e84a4849d17b339f00d4392a050ae53",
    bytes: 256_260_128,
};

/// For live sound (the Noise suppression effect's Voice isolation model).
pub const REALTIME: ModelFile = ModelFile {
    name: "Voice isolation for live sound",
    file: "denoiser_realtime.safetensors",
    url: "https://huggingface.co/inworld/voice-isolator/resolve/9b0285b3fe8403aa8e2f1dbb2165a80a4294c970/denoiser_realtime.safetensors",
    sha256: "76598f05523c0669e76562a8b2f31c9d395fca316e80c907ee11775e7497ae0f",
    bytes: 232_780_800,
};

/// The licence the weights come under, for where the download is offered.
pub const LICENCE: &str = "Apache-2.0";

/// Where the models live in Lightair's data folder.
pub fn folder(data_dir: &Path) -> PathBuf {
    data_dir.join("models").join("voice-isolator")
}

impl ModelFile {
    pub fn path(&self, data_dir: &Path) -> PathBuf {
        folder(data_dir).join(self.file)
    }

    /// Downloaded and the right size (the checksum is checked when it's downloaded).
    pub fn present(&self, data_dir: &Path) -> bool {
        std::fs::metadata(self.path(data_dir)).is_ok_and(|m| m.len() == self.bytes)
    }
}
