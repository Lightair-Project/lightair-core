//! lightair-render's integration tests, one test program (one build and link, not one per file).

mod background;
mod delivery;
mod effects;
mod export;
mod exporter;
mod gpu_target;
mod mix;
mod scene;
mod sequence;
mod support;
mod surface;

/// Reading back what was made: Lightair's own demuxers and decoders (`tests/export/support.rs`).
#[path = "../export/support.rs"]
mod readback;

/// FFmpeg, for the comparison job's tests (`ffmpeg-oracle`): an independent loudness meter.
#[cfg(feature = "ffmpeg-oracle")]
mod oracle {
    /// `ffmpeg` on the PATH (the comparison job installs it); a test that needs it fails without.
    pub fn ffmpeg() -> std::path::PathBuf {
        let exe = if cfg!(windows) { "ffmpeg.exe" } else { "ffmpeg" };
        std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
            .map(|d| d.join(exe))
            .find(|p| p.is_file())
            .expect("ffmpeg on the PATH (ffmpeg-oracle tests compare with it)")
    }
}

/// The sound cache (cleaned voices, effects, proxies, ducking and loudness files) for this run:
/// one folder for every test, emptied when the run starts and kept until it ends. The cache is
/// set once a process, so a test's own temporary folder would be deleted under the tests still
/// using it.
pub fn sound_cache() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let cache = std::path::PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("render-sound-cache");
        let _ = std::fs::remove_dir_all(&cache);
        std::fs::create_dir_all(&cache).unwrap();
        lightair_render::sound::set_cache(cache);
    });
}
