//! `cargo xtask tidy` and `cargo xtask prune`: keep `target/` small without slowing builds.
//!
//! The same file is in lightair-core, lightair, lightair-live and lightair-editor; keep them
//! identical. Why each part is here, with the measurements: lightair-docs `docs/plans/disk-space.md`.
//!
//! What grows in `target/`, and what removes it:
//!
//! - **Object files no program uses** (`prune`, `tidy`, and automatically). On Apple targets with
//!   `split-debuginfo = "unpacked"` (Rust's default there) rustc keeps every program's `.rcgu.o`
//!   files beside it, and each incremental build writes new ones under new names. The repos'
//!   profiles say `split-debuginfo = "off"`, so this only matters for an `unpacked` debugging
//!   build and for objects from before the change. A program's debug map (`nm -ap`, its OSO
//!   entries) names the objects it still uses; the rest go.
//! - **Leftovers of Cargo's older layout** (same). Cargo 1.100 keeps each unit in a directory of its
//!   own, `<profile>/build/<crate>/<hash>/` (`fingerprint`, `out`), and no longer reads the older
//!   `<profile>/deps`, `<profile>/.fingerprint` and `<profile>/build/<crate>-<hash>`. Once a profile
//!   directory has units of the newer layout, those go when they haven't changed for
//!   [`LEFTOVER_AGE`]. A profile directory still built by an older Cargo (only the older layout) is
//!   tidied the older way.
//! - **Incremental caches nobody has compiled with lately** (same): an `incremental/<crate>-<hash>`
//!   folder untouched for [`INCREMENTAL_AGE`]. rustc writes a new session there each time it compiles
//!   that crate, so a folder in use stays. Deleting all of them, as this did before, made the next
//!   build of every crate slow. `tidy` also deletes those untouched since the repo's toolchain
//!   built its first unit here: they belong to an earlier toolchain.
//! - **Stale copies** (`tidy`; automatically only past a size budget). Cargo never deletes the
//!   copies it leaves behind (pins, `dev on`/`off`, Cargo.lock updates, feature sets, toolchains,
//!   check/clippy/test builds). All but the newest [`KEEP`] of each crate and kind go: a kind is the
//!   fingerprint's name (`lib-<name>`, `bin-<name>`, `test-lib-<name>`, `build-script-…`, …) and,
//!   for a library, whether it was built (an rlib) or only checked (an rmeta). A copy still in use
//!   costs a rebuild of that crate, so the automatic run deletes them only while `target/` is over
//!   its budget ([`budget_bytes`]), oldest first.
//! - **Copies from another toolchain** (`tidy` at once; automatically after [`LEFTOVER_AGE`]). A unit
//!   whose fingerprint names another rustc than the newest unit in `target/` can't be used by the
//!   repo's toolchain (`rust-toolchain.toml`): after a toolchain update every older copy is one.
//!
//! While it deletes, it holds Cargo's own locks of every profile directory, so a build that starts
//! meanwhile waits. If a build holds them, `tidy` and `prune` refuse and the automatic run skips.
//! Only `target/` is touched; a profile directory is known by Cargo's lock files, so Xcode's derived
//! data (its own `Build` folders) under `target/` is never taken for one.
//!
//! Commands: `tidy [--dry-run] [--budget] [--all]` (`--budget`: stale copies only past the budget;
//! `--all`: every Lightair repo beside this one, and stream-check), `prune [--all]`, and [`auto`] at
//! the start of the other `cargo xtask` commands.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File, TryLockError};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime};

/// Copies kept per crate and kind. A dev build, a check/clippy run and a test build (or a
/// second feature set) each leave one, so three keeps everything a normal day uses.
const KEEP: usize = 3;

/// An incremental cache untouched this long goes.
const INCREMENTAL_AGE: Duration = Duration::from_secs(7 * 86_400);

/// The older layout's files go once they haven't changed this long (a toolchain switched back
/// briefly would still find them).
const LEFTOVER_AGE: Duration = Duration::from_secs(2 * 86_400);

/// How often [`auto`] prunes, and how often it checks the budget.
const PRUNE_EVERY: Duration = Duration::from_secs(3_600);
const BUDGET_EVERY: Duration = Duration::from_secs(86_400);

/// Cargo's lock files: `.cargo-lock` in the older layout, the build and artifact locks in the newer.
const LOCKS: [&str; 3] = [".cargo-lock", ".cargo-build-lock", ".cargo-artifact-lock"];

/// The repos `--all` covers, by folder beside this one.
const REPOS: [&str; 5] = ["lightair-core", "lightair", "lightair-live", "lightair-editor", "stream-check"];

const LIB_EXTS: [&str; 6] = ["rlib", "rmeta", "a", "dylib", "so", "dll"];

type Result<T = ()> = std::result::Result<T, String>;

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    /// Nothing a build uses: objects, leftovers, old incremental caches.
    Prune,
    /// Prune, then stale copies oldest first while over the budget.
    Budget,
    /// Prune, then every stale copy.
    Full,
}

/// One thing to delete: what it's called, its paths, when it last changed.
struct Item {
    label: String,
    paths: Vec<PathBuf>,
    mtime: SystemTime,
}

/// `cargo xtask tidy [--dry-run] [--budget] [--all]`.
pub fn tidy(root: &Path, args: &[String]) -> Result {
    let flag = |f: &str| args.iter().any(|a| a == f);
    let mode = if flag("--budget") { Mode::Budget } else { Mode::Full };
    each(root, flag("--all"), |r| run(r, mode, flag("--dry-run"), false).map(|_| ()))
}

/// `cargo xtask prune [--all]`: never costs a rebuild.
pub fn prune(root: &Path, args: &[String]) -> Result {
    each(root, args.iter().any(|a| a == "--all"), |r| run(r, Mode::Prune, false, false).map(|_| ()))
}

/// At the start of a `cargo xtask` command: prunes at most once every [`PRUNE_EVERY`], and once
/// every [`BUDGET_EVERY`] deletes stale copies past the budget. Silent unless it frees something;
/// skips while a build holds the target directory, and tries again next time.
pub fn auto(root: &Path) {
    let target = root.join("target");
    if !target.is_dir() {
        return;
    }
    let budget_due = due(&target.join(".tidy-budget"), BUDGET_EVERY);
    if !budget_due && !due(&target.join(".tidy-prune"), PRUNE_EVERY) {
        return;
    }
    let mode = if budget_due { Mode::Budget } else { Mode::Prune };
    if let Ok(freed) = run(root, mode, false, true) {
        let _ = File::create(target.join(".tidy-prune"));
        if budget_due {
            let _ = File::create(target.join(".tidy-budget"));
        }
        if freed >= 100_000_000 {
            eprintln!("tidy: freed {} in target/ (cargo xtask tidy --dry-run lists more)", human(freed));
        }
    }
}

/// `f` on this repo, or with `all` on every repo of [`REPOS`] beside it that has a `target/`.
fn each(root: &Path, all: bool, f: impl Fn(&Path) -> Result) -> Result {
    if !all {
        return f(root);
    }
    let parent = root.parent().unwrap_or(root);
    let mut failed = Vec::new();
    for name in REPOS {
        let repo = parent.join(name);
        if !repo.join("target").is_dir() {
            continue;
        }
        println!("== {name}");
        if let Err(e) = f(&repo) {
            println!("{name}: {e}");
            failed.push(name);
        }
    }
    if failed.is_empty() { Ok(()) } else { Err(format!("not tidied: {}", failed.join(", "))) }
}

/// The size `target/` may reach before [`Mode::Budget`] deletes stale copies, in bytes:
/// `LIGHTAIR_TARGET_BUDGET_GB`, else a default per repo (the mobile apps build for several
/// targets, so theirs is larger).
fn budget_bytes(root: &Path) -> u64 {
    let gb = std::env::var("LIGHTAIR_TARGET_BUDGET_GB").ok().and_then(|v| v.parse::<u64>().ok()).unwrap_or_else(|| {
        match file_name(root).as_str() {
            "lightair" => 25,
            "lightair-core" => 15,
            "lightair-live" => 40,
            "lightair-editor" => 25,
            _ => 10,
        }
    });
    gb * 1_000_000_000
}

/// One repo's `target/`. Returns the bytes freed (or that would be, with `dry_run`).
fn run(root: &Path, mode: Mode, dry_run: bool, quiet: bool) -> Result<u64> {
    let target = root.join("target");
    if !target.is_dir() {
        if !quiet {
            println!("tidy: no target/ directory, nothing to do");
        }
        return Ok(0);
    }
    let _locks = match lock(&target) {
        Some(locks) => locks,
        None if dry_run => {
            println!("(a cargo build is running; a real run would refuse)");
            Vec::new()
        }
        None => return Err("a cargo build holds the target directory's lock; run this when it finishes".into()),
    };
    let say = |s: String| {
        if !quiet {
            println!("{s}");
        }
    };
    let verb = if dry_run { "would free" } else { "freed" };
    let mut seen = HashSet::new(); // (dev, inode): hard links count once
    let mut total = 0u64;
    let mut stale_all: Vec<(String, Item)> = Vec::new();
    let mut other_all: Vec<(String, Item)> = Vec::new();

    let groups = profile_groups(&target);
    let current = current_rustc(&groups);
    // Explicitly asked: incremental caches from before the toolchain's first unit here are an
    // earlier toolchain's (the automatic run keeps to their age, in case a toolchain was tried).
    let switched = if mode == Mode::Full { first_built(&groups, current) } else { None };
    for (group, profiles) in groups {
        let (mut left, mut inc) = (Vec::new(), Vec::new());
        let (mut objects, mut object_bytes) = (0, 0);
        for p in &profiles {
            let newer = has_units(p);
            if newer {
                left.extend(leftovers(p, &target));
            }
            inc.extend(old_incremental(p, &target, switched));
            for dir in object_dirs(p, newer) {
                let (n, b) = prune_objects(&dir, dry_run);
                objects += n;
                object_bytes += b;
            }
            if mode != Mode::Prune {
                let (dead, stale) = if newer {
                    let grace = if mode == Mode::Full { Duration::ZERO } else { LEFTOVER_AGE };
                    stale_units(p, &target, grace, current)
                } else {
                    (Vec::new(), stale_in(p, &target))
                };
                other_all.extend(dead.into_iter().map(|i| (group.clone(), i)));
                stale_all.extend(stale.into_iter().map(|i| (group.clone(), i)));
            }
        }
        let left_bytes = delete(&left, &target, dry_run, quiet, &mut seen)?;
        let inc_bytes = delete(&inc, &target, dry_run, quiet, &mut seen)?;
        total += left_bytes + inc_bytes + object_bytes;
        if left_bytes + inc_bytes + object_bytes > 0 {
            say(format!(
                "{group}: {verb} {} ({objects} unused object files {}, older layout {}, {} old incremental caches {})",
                human(left_bytes + inc_bytes + object_bytes),
                human(object_bytes),
                human(left_bytes),
                inc.len(),
                human(inc_bytes),
            ));
        }
    }

    // Copies another toolchain built go whatever the budget: nothing can use them.
    let mut by_group: Vec<(String, usize, u64)> = Vec::new();
    for (group, item) in &other_all {
        let bytes = delete(std::slice::from_ref(item), &target, dry_run, true, &mut seen)?;
        match by_group.iter_mut().find(|g| &g.0 == group) {
            Some(g) => {
                g.1 += 1;
                g.2 += bytes;
            }
            None => by_group.push((group.clone(), 1, bytes)),
        }
        total += bytes;
    }
    for (group, n, bytes) in by_group {
        say(format!("{group}: {verb} {} ({n} copies another toolchain built)", human(bytes)));
    }

    if mode != Mode::Prune && !stale_all.is_empty() {
        // Oldest first, so a budget stops before the copies most likely still in use.
        stale_all.sort_by_key(|(_, i)| i.mtime);
        let mut over = if mode == Mode::Budget {
            let used = size(&target, &mut HashSet::new());
            let budget = budget_bytes(root);
            say(format!("target/ holds {}, budget {}", human(used), human(budget)));
            used.saturating_sub(budget)
        } else {
            u64::MAX
        };
        let mut by_group: HashMap<String, (usize, u64)> = HashMap::new();
        for (group, item) in &stale_all {
            if over == 0 {
                break;
            }
            let bytes = delete(std::slice::from_ref(item), &target, dry_run, quiet || mode == Mode::Budget, &mut seen)?;
            over = over.saturating_sub(bytes.max(1));
            let e = by_group.entry(group.clone()).or_default();
            e.0 += 1;
            e.1 += bytes;
            total += bytes;
        }
        let mut groups: Vec<_> = by_group.into_iter().collect();
        groups.sort();
        for (group, (n, bytes)) in groups {
            say(format!("{group}: {verb} {} ({n} stale copies)", human(bytes)));
        }
    }
    say(format!("total {verb}: {}", human(total)));
    Ok(total)
}

/// Deletes (or with `dry_run` lists) the items; returns the bytes they held.
fn delete(items: &[Item], target: &Path, dry_run: bool, quiet: bool, seen: &mut HashSet<(u64, u64)>) -> Result<u64> {
    let mut total = 0;
    for item in items {
        let bytes: u64 = item.paths.iter().map(|p| size(p, seen)).sum();
        if dry_run && !quiet {
            println!("  {:>10}  {}", human(bytes), item.label);
        }
        if !dry_run {
            for p in &item.paths {
                remove(p, target)?;
            }
        }
        total += bytes;
    }
    Ok(total)
}

/// The profile directories of `target/` (`target/<profile>` and `target/<triple>/<profile>`),
/// grouped by triple; the host's are "host".
fn profile_groups(target: &Path) -> Vec<(String, Vec<PathBuf>)> {
    let mut groups: Vec<(String, Vec<PathBuf>)> = Vec::new();
    let mut add = |name: &str, dir: PathBuf| match groups.iter_mut().find(|g| g.0 == name) {
        Some(g) => g.1.push(dir),
        None => groups.push((name.to_string(), vec![dir])),
    };
    for entry in subdirs(target) {
        if is_profile(&entry) {
            add("host", entry);
        } else {
            let name = file_name(&entry);
            for profile in subdirs(&entry) {
                if is_profile(&profile) {
                    add(&name, profile);
                }
            }
        }
    }
    groups.sort_by(|a, b| a.0.cmp(&b.0));
    groups
}

/// A Cargo profile directory: Cargo's lock beside `deps` or `build`.
fn is_profile(dir: &Path) -> bool {
    (dir.join("deps").is_dir() || dir.join("build").is_dir()) && LOCKS.iter().any(|l| dir.join(l).is_file())
}

/// True when the profile directory has units of Cargo's newer layout
/// (`build/<crate>/<hash>/fingerprint`).
fn has_units(profile: &Path) -> bool {
    subdirs(&profile.join("build")).iter().any(|k| subdirs(k).iter().any(|u| u.join("fingerprint").is_dir()))
}

/// The unit directories of one crate in the newer layout.
fn units(krate: &Path) -> Vec<PathBuf> {
    subdirs(krate).into_iter().filter(|u| u.join("fingerprint").is_dir()).collect()
}

/// A unit's kind: its fingerprint's name, and for a library whether it was built or only checked.
fn kind(unit: &Path) -> String {
    let name = read(&unit.join("fingerprint"))
        .iter()
        .map(|p| file_name(p))
        .find_map(|n| n.strip_suffix(".json").map(str::to_string))
        .unwrap_or_default();
    let out = read(&unit.join("out"));
    let has = |ext: &str| out.iter().any(|p| file_name(p).ends_with(ext));
    if has(".rlib") {
        format!("{name} rlib")
    } else if has(".rmeta") {
        format!("{name} rmeta")
    } else {
        name
    }
}

/// When a unit was last built: its fingerprint's files are rewritten on every build of it.
fn unit_time(unit: &Path) -> SystemTime {
    newest_inside(&unit.join("fingerprint")).max(newest_inside(unit)).max(newest_inside(&unit.join("out")))
}

/// The older layout's files in a profile directory that has newer units: `deps`, `.fingerprint`
/// and `build/<crate>-<hash>`, once unchanged for [`LEFTOVER_AGE`].
fn leftovers(profile: &Path, target: &Path) -> Vec<Item> {
    let mut items = Vec::new();
    let mut take = |path: PathBuf| {
        let mtime = newest_inside(&path);
        if age(mtime) >= LEFTOVER_AGE {
            items.push(Item { label: rel(target, &path), paths: vec![path], mtime });
        }
    };
    for sub in ["deps", ".fingerprint"] {
        if profile.join(sub).is_dir() {
            take(profile.join(sub));
        }
    }
    for e in subdirs(&profile.join("build")) {
        let name = file_name(&e);
        let hashed =
            name.rsplit_once('-').is_some_and(|(_, h)| h.len() == 16 && h.bytes().all(|b| b.is_ascii_hexdigit()));
        if hashed && units(&e).is_empty() {
            take(e);
        }
    }
    items
}

/// Incremental caches untouched for [`INCREMENTAL_AGE`], or since `switched`.
fn old_incremental(profile: &Path, target: &Path, switched: Option<SystemTime>) -> Vec<Item> {
    subdirs(&profile.join("incremental"))
        .into_iter()
        .filter_map(|e| {
            let mtime = newest_inside(&e);
            let old = age(mtime) >= INCREMENTAL_AGE || switched.is_some_and(|s| mtime < s);
            old.then(|| Item { label: rel(target, &e), paths: vec![e], mtime })
        })
        .collect()
}

/// When the toolchain `current` built its first unit still in `target/`.
fn first_built(groups: &[(String, Vec<PathBuf>)], current: Option<u64>) -> Option<SystemTime> {
    let current = current?;
    let mut first: Option<SystemTime> = None;
    for profile in groups.iter().flat_map(|g| &g.1) {
        for krate in subdirs(&profile.join("build")) {
            for unit in units(&krate) {
                if unit_rustc(&unit) == Some(current) {
                    let t = newest_inside(&unit.join("fingerprint"));
                    first = Some(first.map_or(t, |f| f.min(t)));
                }
            }
        }
    }
    first
}

/// The folders where programs keep their objects: each unit's `out` in the newer layout (not a
/// build script's run, whose `out` is the script's own output), `deps` in the older.
fn object_dirs(profile: &Path, newer: bool) -> Vec<PathBuf> {
    if !newer {
        return vec![profile.join("deps")].into_iter().filter(|d| d.is_dir()).collect();
    }
    let mut dirs = Vec::new();
    for krate in subdirs(&profile.join("build")) {
        for unit in units(&krate) {
            if !kind(&unit).starts_with("run-build-script") && unit.join("out").is_dir() {
                dirs.push(unit.join("out"));
            }
        }
    }
    dirs
}

/// Deletes the object files in one folder that no program or dynamic library there refers to.
/// Returns (files, bytes).
///
/// Static libraries and rlibs carry their objects inside, so none of theirs are needed.
fn prune_objects(dir: &Path, dry_run: bool) -> (usize, u64) {
    if !cfg!(target_os = "macos") {
        return (0, 0);
    }
    let mut objects = Vec::new();
    let mut programs = Vec::new();
    for e in read(dir) {
        let name = file_name(&e);
        if name.ends_with(".rcgu.o") {
            objects.push(e);
        } else if name.ends_with(".dylib") || !name.contains('.') {
            programs.push(e);
        }
    }
    if objects.is_empty() {
        return (0, 0);
    }
    let used: HashSet<String> = std::thread::scope(|s| {
        let jobs: Vec<_> = programs
            .chunks(programs.len().div_ceil(8).max(1))
            .map(|chunk| {
                s.spawn(move || {
                    let mut names = Vec::new();
                    for p in chunk {
                        let Ok(out) = Command::new("nm").arg("-ap").arg(p).output() else { continue };
                        for line in String::from_utf8_lossy(&out.stdout).lines() {
                            if let Some((_, path)) = line.split_once(" OSO ") {
                                names.push(path.rsplit('/').next().unwrap_or(path).to_string());
                            }
                        }
                    }
                    names
                })
            })
            .collect();
        jobs.into_iter().flat_map(|j| j.join().unwrap_or_default()).collect()
    });
    let (mut files, mut bytes) = (0, 0);
    for o in objects {
        if used.contains(&file_name(&o)) {
            continue;
        }
        let size = fs::symlink_metadata(&o).map_or(0, |m| disk(&m).0);
        if dry_run || fs::remove_file(&o).is_ok() {
            files += 1;
            bytes += size;
        }
    }
    (files, bytes)
}

/// The rustc of the newest unit in any profile directory: the repo's toolchain.
fn current_rustc(groups: &[(String, Vec<PathBuf>)]) -> Option<u64> {
    let mut newest: Option<(SystemTime, PathBuf)> = None;
    for profile in groups.iter().flat_map(|g| &g.1) {
        for krate in subdirs(&profile.join("build")) {
            for unit in units(&krate) {
                let t = newest_inside(&unit.join("fingerprint"));
                if newest.as_ref().is_none_or(|n| t > n.0) {
                    newest = Some((t, unit));
                }
            }
        }
    }
    unit_rustc(&newest?.1)
}

/// The stale units of a profile directory in the newer layout. First, units built by another
/// rustc than `current`, once older than `grace`; then in `build/<crate>/`, all but the newest
/// [`KEEP`] unit directories of each kind.
fn stale_units(profile: &Path, target: &Path, grace: Duration, current: Option<u64>) -> (Vec<Item>, Vec<Item>) {
    let mut all = Vec::new();
    for krate in subdirs(&profile.join("build")) {
        for unit in units(&krate) {
            let key = format!("{} {}", file_name(&krate), kind(&unit));
            all.push((key, unit_time(&unit), unit_rustc(&unit), unit));
        }
    }
    let mut other = Vec::new();
    let mut by_kind: HashMap<String, Vec<(SystemTime, PathBuf)>> = HashMap::new();
    for (key, mtime, rustc, unit) in all {
        if current.is_some() && rustc.is_some() && rustc != current && age(mtime) >= grace {
            other.push(Item { label: rel(target, &unit), paths: vec![unit], mtime });
        } else {
            by_kind.entry(key).or_default().push((mtime, unit));
        }
    }
    let mut stale = Vec::new();
    for (_, mut units) in by_kind {
        units.sort_by_key(|u| std::cmp::Reverse(u.0));
        for (mtime, unit) in units.into_iter().skip(KEEP) {
            stale.push(Item { label: rel(target, &unit), paths: vec![unit], mtime });
        }
    }
    (other, stale)
}

/// The rustc a unit was built with, as Cargo records it in the unit's fingerprint (a hash of
/// `rustc -vV`).
fn unit_rustc(unit: &Path) -> Option<u64> {
    let json = read(&unit.join("fingerprint")).into_iter().find(|p| file_name(p).ends_with(".json"))?;
    let text = fs::read_to_string(json).ok()?;
    let rest = text.split_once("\"rustc\":")?.1;
    rest[..rest.find(|c: char| !c.is_ascii_digit())?].parse().ok()
}

/// The stale copies in a profile directory of the older layout: units in `deps`, then their
/// `.fingerprint` and `build` entries, and entries no `deps` file points at.
fn stale_in(profile: &Path, target: &Path) -> Vec<Item> {
    struct Unit {
        hash: String,
        mtime: SystemTime,
        paths: Vec<PathBuf>,
    }
    // (stem, hash) -> (files, is a library, newest mtime)
    let mut units: HashMap<(String, String), (Vec<PathBuf>, bool, SystemTime)> = HashMap::new();
    for e in read(&profile.join("deps")) {
        let name = file_name(&e);
        let (base, ext) = name.rsplit_once('.').unwrap_or((name.as_str(), ""));
        let Some((stem, hash)) = base.rsplit_once('-') else { continue };
        if hash.len() != 16 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        let mtime = fs::symlink_metadata(&e).and_then(|m| m.modified()).unwrap_or(SystemTime::UNIX_EPOCH);
        let u =
            units.entry((stem.to_string(), hash.to_string())).or_insert((Vec::new(), false, SystemTime::UNIX_EPOCH));
        u.1 |= LIB_EXTS.contains(&ext);
        u.2 = u.2.max(mtime);
        u.0.push(e);
    }

    // Group by (stem, is a library); keep the newest KEEP of each.
    let mut grouped: HashMap<(String, bool), Vec<Unit>> = HashMap::new();
    for ((stem, hash), (paths, lib, mtime)) in units {
        grouped.entry((stem, lib)).or_default().push(Unit { hash, mtime, paths });
    }
    let mut items = Vec::new();
    let mut dead = HashSet::new();
    let mut live = HashSet::new();
    for ((stem, _), mut copies) in grouped {
        copies.sort_by_key(|c| std::cmp::Reverse(c.mtime));
        for (i, c) in copies.into_iter().enumerate() {
            if i < KEEP {
                live.insert(c.hash);
            } else {
                items.push(Item {
                    label: format!("{}/{stem}-{}", rel(target, profile), c.hash),
                    paths: c.paths,
                    mtime: c.mtime,
                });
                dead.insert(c.hash);
            }
        }
    }
    for sub in [".fingerprint", "build"] {
        // Entries of deleted copies, then entries no deps file points at (build-script runs,
        // removed crates): per package the newest 2 * KEEP stay (a build script leaves a compile
        // and a run directory per variant).
        let mut by_pkg: HashMap<String, Vec<(SystemTime, PathBuf)>> = HashMap::new();
        for e in read(&profile.join(sub)) {
            let name = file_name(&e);
            let Some((pkg, hash)) = name.rsplit_once('-') else { continue };
            let mtime = newest_inside(&e);
            if dead.contains(hash) && !live.contains(hash) {
                items.push(Item { label: rel(target, &e), paths: vec![e], mtime });
            } else if !live.contains(hash) {
                by_pkg.entry(pkg.to_string()).or_default().push((mtime, e));
            }
        }
        for (_, mut v) in by_pkg {
            v.sort_by_key(|c| std::cmp::Reverse(c.0));
            for (mtime, e) in v.into_iter().skip(2 * KEEP) {
                items.push(Item { label: rel(target, &e), paths: vec![e], mtime });
            }
        }
    }
    items
}

/// Takes Cargo's lock in every profile directory, as Cargo does, so no build starts while files
/// go. `None` when a build holds one.
fn lock(target: &Path) -> Option<Vec<File>> {
    let mut dirs = vec![target.to_path_buf()];
    for d in subdirs(target) {
        dirs.extend(subdirs(&d));
        dirs.push(d);
    }
    let mut held = Vec::new();
    for d in dirs {
        for name in LOCKS {
            let Ok(f) = File::options().read(true).write(true).open(d.join(name)) else { continue };
            match f.try_lock() {
                Ok(()) => held.push(f),
                Err(TryLockError::WouldBlock) => return None,
                Err(TryLockError::Error(_)) => {}
            }
        }
    }
    Some(held)
}

/// True when the stamp file is missing or older than `every`.
fn due(stamp: &Path, every: Duration) -> bool {
    fs::metadata(stamp).and_then(|m| m.modified()).map_or(true, |t| age(t) >= every)
}

fn age(t: SystemTime) -> Duration {
    SystemTime::now().duration_since(t).unwrap_or_default()
}

/// The newest mtime of a directory and the files directly in it (cargo rewrites files in place,
/// which doesn't touch the directory's own time).
fn newest_inside(dir: &Path) -> SystemTime {
    let m = |p: &Path| fs::symlink_metadata(p).and_then(|m| m.modified()).unwrap_or(SystemTime::UNIX_EPOCH);
    read(dir).iter().map(|p| m(p)).chain([m(dir)]).max().unwrap_or(SystemTime::UNIX_EPOCH)
}

fn read(dir: &Path) -> Vec<PathBuf> {
    fs::read_dir(dir).map(|d| d.flatten().map(|e| e.path()).collect()).unwrap_or_default()
}

/// Child directories, symlinks not followed.
fn subdirs(dir: &Path) -> Vec<PathBuf> {
    read(dir).into_iter().filter(|p| fs::symlink_metadata(p).map(|m| m.is_dir()).unwrap_or(false)).collect()
}

fn file_name(p: &Path) -> String {
    p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

fn rel(target: &Path, p: &Path) -> String {
    p.strip_prefix(target).unwrap_or(p).display().to_string()
}

/// Disk used by a file or tree, counting each hard-linked inode once per run.
fn size(p: &Path, seen: &mut HashSet<(u64, u64)>) -> u64 {
    let Ok(m) = fs::symlink_metadata(p) else { return 0 };
    if m.is_dir() {
        return read(p).iter().map(|c| size(c, seen)).sum();
    }
    match disk(&m) {
        (_, Some(id)) if !seen.insert(id) => 0,
        (bytes, _) => bytes,
    }
}

fn remove(p: &Path, target: &Path) -> Result {
    if !p.starts_with(target) {
        return Err(format!("refusing to delete {} outside target/", p.display()));
    }
    let m = match fs::symlink_metadata(p) {
        Ok(m) => m,
        Err(_) => return Ok(()), // already gone (a hard link's other name, or a parent removed)
    };
    let r = if m.is_dir() { fs::remove_dir_all(p) } else { fs::remove_file(p) };
    r.map_err(|e| format!("{}: {e}", p.display()))
}

fn human(bytes: u64) -> String {
    let b = bytes as f64;
    if b >= 1e9 {
        format!("{:.1} GB", b / 1e9)
    } else if b >= 1e6 {
        format!("{:.1} MB", b / 1e6)
    } else {
        format!("{:.0} KB", b / 1e3)
    }
}

/// The disk a file takes, and (on Unix) its device and inode, so hard links count once.
#[cfg(unix)]
fn disk(m: &fs::Metadata) -> (u64, Option<(u64, u64)>) {
    use std::os::unix::fs::MetadataExt;
    (m.blocks() * 512, Some((m.dev(), m.ino())))
}

/// The disk a file takes: its length (no inodes to tell hard links apart).
#[cfg(not(unix))]
fn disk(m: &fs::Metadata) -> (u64, Option<(u64, u64)>) {
    (m.len(), None)
}
