//! Prints a composition as JSON: what Lightair reads from it, its lint problems and its hash.
//!
//! `cargo run -p lightair-composition --example inspect -- <folder or .html>`
//!
//! Output: `{ "composition": {…} | null, "error": "…" | null, "problems": [ … ], "hash": "…" }`.
//! Exits with 1 when the composition can't be read or has an error-level problem.

use std::path::PathBuf;

use lightair_composition::Severity;

fn main() {
    let Some(path) = std::env::args_os().nth(1).map(PathBuf::from) else {
        eprintln!("usage: inspect <composition folder or .html file>");
        std::process::exit(2);
    };
    let (composition, error) = match lightair_composition::open(&path) {
        Ok(c) => (Some(c), None),
        Err(e) => (None, Some(e.to_string())),
    };
    let problems = lightair_composition::lint_path(&path).unwrap_or_default();
    let folder = if path.is_dir() { path.clone() } else { path.parent().map(PathBuf::from).unwrap_or_default() };
    let hash = lightair_composition::hash(&folder).ok();
    let failed = error.is_some() || problems.iter().any(|p| p.severity == Severity::Error);
    let out = serde_json::json!({
        "composition": composition,
        "error": error,
        "problems": problems,
        "hash": hash,
    });
    println!("{}", serde_json::to_string_pretty(&out).unwrap_or_default());
    std::process::exit(i32::from(failed));
}
