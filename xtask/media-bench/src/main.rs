//! `cargo xtask media-bench [corpus|run|table] [--only <path>] [--quick]`
//!
//! - `corpus [--quick] [--force]`: makes the corpus in `~/Library/Caches/lightair-media-corpus/`
//!   (macOS) or `%LOCALAPPDATA%\lightair-media-corpus\` (Windows).
//! - `run [--only <path>] [--quick]`: times each §3.3 path (Lightair, FFmpeg's best settings,
//!   FFmpeg as Lightair runs it today), prints the table and writes `results-<date>.json`.
//! - `table`: prints the latest results as the Markdown table for the plan.
//!
//! A bench tool: it runs FFmpeg as a program and is never shipped.

mod avf;
mod colour_ref;
mod corpus;
mod lightair;
#[cfg(feature = "lightair")]
mod lightair_real;
mod metrics;
mod paths;
mod platform;
mod proc;
mod table;

use std::process::Command;

use serde_json::{Value, json};

fn sh(cmd: &str, args: &[&str]) -> String {
    Command::new(cmd)
        .args(args)
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default()
}

/// The machine the results were measured on.
#[cfg(not(windows))]
fn machine() -> Value {
    json!({
        "cpu": sh("sysctl", &["-n", "machdep.cpu.brand_string"]),
        "macos": sh("sw_vers", &["-productVersion"]),
        "ffmpeg": sh(proc::ffmpeg_bin(), &["-version"]).lines().next().unwrap_or("").to_string(),
    })
}

/// The machine the results were measured on: the processor's name from the registry, the
/// graphics cards and the Windows version.
#[cfg(windows)]
fn machine() -> Value {
    let reg =
        sh("reg", &["query", r"HKLM\HARDWARE\DESCRIPTION\System\CentralProcessor\0", "/v", "ProcessorNameString"]);
    let cpu = reg.lines().find_map(|l| l.split_once("REG_SZ").map(|(_, v)| v.trim().to_string())).unwrap_or_default();
    let gpu = sh("powershell", &["-NoProfile", "-Command", "(Get-CimInstance Win32_VideoController).Name -join ' + '"]);
    // "Microsoft Windows [Version 10.0.26100.1234]"
    let ver = sh("cmd", &["/c", "ver"]);
    let ver = ver.rsplit_once("Version ").map_or(ver.as_str(), |(_, v)| v.trim_end_matches(']')).to_string();
    json!({
        "cpu": cpu,
        "gpu": gpu,
        "windows": ver,
        "ffmpeg": sh(proc::ffmpeg_bin(), &["-version"]).lines().next().unwrap_or("").to_string(),
    })
}

fn latest_results() -> Option<std::path::PathBuf> {
    let mut f: Vec<_> = std::fs::read_dir(corpus::dir())
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("results-") && n.ends_with(".json"))
        })
        .collect();
    f.sort();
    f.pop()
}

fn print_table(v: &Value) {
    let m = &v["machine"];
    // results made on Windows name the OS and the graphics cards under their own keys
    let os = match m["windows"].as_str() {
        Some(w) => format!("{}, Windows {w}", m["gpu"].as_str().unwrap_or("?")),
        None => format!("macOS {}", m["macos"].as_str().unwrap_or("?")),
    };
    println!(
        "Machine: {}, {os}, {}; date {}.",
        m["cpu"].as_str().unwrap_or("?"),
        m["ffmpeg"].as_str().unwrap_or("?"),
        v["date"].as_str().unwrap_or("?")
    );
    println!(
        "Lightair side built in: {}.\n",
        if v["lightair_linked"] == true { "yes" } else { "no (lightair-media not linked)" }
    );
    println!("{}", table::markdown(v["rows"].as_array().map(Vec::as_slice).unwrap_or(&[])));
}

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let flag = |f: &str| args.iter().any(|a| a == f);
    let only = args.iter().position(|a| a == "--only").and_then(|i| args.get(i + 1)).cloned();
    match args.first().map(String::as_str) {
        Some("corpus") => {
            anyhow::ensure!(corpus::has_ffmpeg(), "{} not found", proc::ffmpeg_bin());
            corpus::make(flag("--quick"), flag("--force"))
        }
        Some("table") => {
            let p =
                latest_results().ok_or_else(|| anyhow::anyhow!("no results yet: run `cargo xtask media-bench run`"))?;
            print_table(&serde_json::from_slice(&std::fs::read(p)?)?);
            Ok(())
        }
        Some("run") => {
            anyhow::ensure!(corpus::has_ffmpeg(), "{} not found", proc::ffmpeg_bin());
            anyhow::ensure!(
                corpus::dir().join("manifest.json").exists(),
                "no corpus: run `cargo xtask media-bench corpus` first"
            );
            let ctx = paths::Ctx { quick: flag("--quick"), only };
            let rows = paths::run_all(&ctx);
            let mut rows_json: Vec<Value> = rows.iter().map(table::Row::to_json).collect();
            let file = corpus::dir().join(format!("results-{}.json", table::today()));
            // `--only` re-measures some sections: they replace theirs in today's results
            if ctx.only.is_some()
                && let Some(old) = std::fs::read(&file).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok())
            {
                let redone: Vec<&str> = rows_json.iter().filter_map(|r| r["id"].as_str()).collect();
                let mut merged: Vec<Value> = old["rows"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|r| !redone.contains(&r["id"].as_str().unwrap_or("")))
                    .collect();
                merged.extend(rows_json);
                rows_json = merged;
            }
            let v = json!({
                "date": table::today(),
                "quick": ctx.quick,
                "machine": machine(),
                "lightair_linked": cfg!(feature = "lightair"),
                "rows": rows_json,
            });
            std::fs::write(&file, serde_json::to_string_pretty(&v)?)?;
            print_table(&v);
            eprintln!("results: {}", file.display());
            Ok(())
        }
        _ => anyhow::bail!("usage: media-bench corpus [--quick] [--force] | run [--only <path>] [--quick] | table"),
    }
}
