//! `cargo xtask <command>`: lightair-core's chores.
//!
//! - `check`: what runs before a push (there's no hosted CI): clippy and every test.
//! - `dev on | off | status`: the apps beside this repo build against this checkout, or their pins
//!   again (`dev.rs`).
//! - `ship [--push] [--only desktop,live,editor] [--dry-run]`: checks and pushes lightair-core,
//!   then pins, checks and commits each linked app (`dev.rs`).
//! - `fonts-catalog [--commit <sha>]`: regenerates the font catalogue from `google/fonts`
//!   (docs/fonts.md §4).
//! - `fonts-bundle [<folder>]`: downloads the bundled font set, checked against the catalogue
//!   (docs/fonts.md §3).
//! - `media-bench [corpus|run|table] [--only <path>] [--quick]`: Lightair's media paths against
//!   FFmpeg's (`media_bench.rs`).
//! - `tidy [--dry-run] [--budget] [--all]` and `prune [--all]`: keep `target/` small; `--all` does
//!   every Lightair repo beside this one (`tidy.rs`, the same file as in the apps). The other
//!   commands prune first, at most once an hour.

mod dev;
mod fonts;
mod media_bench;
mod tidy;

use std::process::Command;

fn run(cmd: &mut Command) -> anyhow::Result<()> {
    eprintln!("$ {cmd:?}");
    let status = cmd.status()?;
    anyhow::ensure!(status.success(), "{cmd:?} failed");
    Ok(())
}

fn check() -> anyhow::Result<()> {
    run(Command::new("cargo").args(["clippy", "--workspace", "--all-targets", "--", "-D", "warnings"]))?;
    run(Command::new("cargo").args(["test", "--workspace"]))?;
    eprintln!("lightair-core: all checks passed");
    Ok(())
}

fn root() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap().to_path_buf()
}

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    if !matches!(args.get(1).map(String::as_str), Some("tidy" | "prune") | None) {
        tidy::auto(&root());
    }
    match args.get(1).map(String::as_str) {
        Some("check") => check(),
        Some("dev") => dev::dev(&args[2..]),
        Some("ship") => dev::ship(&args[2..]),
        Some("fonts-catalog") => {
            let commit = args.iter().position(|a| a == "--commit").and_then(|i| args.get(i + 1)).cloned();
            fonts::catalog(commit)
        }
        Some("fonts-bundle") => fonts::bundle(args.get(2).map(std::path::PathBuf::from)),
        Some("media-bench") => media_bench::media_bench(&args[2..]),
        Some("tidy") => tidy::tidy(&root(), &args[2..]).map_err(anyhow::Error::msg),
        Some("prune") => tidy::prune(&root(), &args[2..]).map_err(anyhow::Error::msg),
        _ => {
            eprintln!(
                "usage: cargo xtask check | dev on|off|status | ship [--push] [--only desktop,live,editor] [--dry-run] | fonts-catalog [--commit <sha>] | fonts-bundle [<folder>] | media-bench [corpus|run|table] [--only <path>] [--quick] | tidy [--dry-run] [--budget] [--all] | prune [--all]"
            );
            std::process::exit(2);
        }
    }
}
