//! `cargo xtask media-bench [corpus|run|table] [--only <path>] [--quick]`: Lightair's media
//! paths measured against FFmpeg's (plan: ffmpeg-free.md §3.3, §12).
//!
//! The bench itself is the `lightair-media-bench` crate (`xtask/media-bench`), its own crate so
//! that xtask's other commands don't compile the media stack: this builds it in release, with
//! Lightair's side (`--features lightair`) when `lightair-media` builds, and without it (every
//! Lightair column reads "pending") when it doesn't, then runs it with the arguments.

use std::process::Command;

pub fn media_bench(args: &[String]) -> anyhow::Result<()> {
    let base = ["--release", "-p", "lightair-media-bench"];
    let linked = Command::new("cargo").arg("build").args(base).args(["--features", "lightair"]).status()?.success();
    if !linked {
        eprintln!("media-bench: lightair-media doesn't build right now; running without Lightair's side");
    }
    let mut run = Command::new("cargo");
    run.arg("run").args(base);
    if linked {
        run.args(["--features", "lightair"]);
    }
    let args = if args.is_empty() { vec!["run".to_string()] } else { args.to_vec() };
    let status = run.arg("--").args(&args).status()?;
    anyhow::ensure!(status.success(), "media-bench failed");
    Ok(())
}
