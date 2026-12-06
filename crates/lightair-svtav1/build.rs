//! Finds or builds SVT-AV1's encoder and tells the crate whether it is linked.
//!
//! In order:
//!
//! 1. `LIGHTAIR_SVTAV1_LIB_DIR` (and optionally `LIGHTAIR_SVTAV1_LIB_NAME`, default
//!    `SvtAv1Enc`): a directory holding a prebuilt static library. This is how Windows CI
//!    provides it (vcpkg's `svt-av1:x64-windows-static-md`), and any shipped build that brings
//!    its own.
//! 2. `LIGHTAIR_SVTAV1_SOURCE=build`: downloads the official release tarball (pinned by SHA-256
//!    below), builds a static `libSvtAv1Enc.a` into `OUT_DIR` with CMake and the platform's C
//!    compiler (x86-64 also needs `nasm`). macOS and Linux. Nothing is downloaded unless this
//!    variable is set.
//! 3. `pkg-config` (a developer's Homebrew or distribution package), statically when a static
//!    library exists, otherwise against the shared one (fine to develop with, not to ship).
//!
//! `LIGHTAIR_REQUIRE_CODECS=1` makes a missing library a build error instead (for release and
//! CI builds, so a build can't ship without the codec).
//!
//! When none of them finds a library (or the target is not the host and nothing was given), the
//! crate still compiles: `lightair_svtav1::AVAILABLE` is `false` and every constructor returns
//! `Error::Unavailable`.

use std::env;
use std::path::{Path, PathBuf};
use std::process::Command;

const VERSION: &str = "3.1.2";
const URL: &str = "https://gitlab.com/AOMediaCodec/SVT-AV1/-/archive/v3.1.2/SVT-AV1-v3.1.2.tar.bz2";
const SHA256: &str = "802e9bb2b14f66e8c638f54857ccb84d3536144b0ae18b9f568bbf2314d2de88";

fn main() {
    println!("cargo::rustc-check-cfg=cfg(svtav1_linked)");
    println!("cargo:rerun-if-changed=build.rs");
    for var in [
        "LIGHTAIR_SVTAV1_LIB_DIR",
        "LIGHTAIR_SVTAV1_LIB_NAME",
        "LIGHTAIR_SVTAV1_SOURCE",
        "PKG_CONFIG_PATH",
        "LIGHTAIR_REQUIRE_CODECS",
    ] {
        println!("cargo:rerun-if-env-changed={var}");
    }
    let linked = from_lib_dir() || from_source() || from_pkg_config();
    if linked {
        println!("cargo:rustc-cfg=svtav1_linked");
    } else if env::var("LIGHTAIR_REQUIRE_CODECS").is_ok_and(|v| !v.is_empty() && v != "0") {
        panic!(
            "lightair-svtav1: the library was not found and LIGHTAIR_REQUIRE_CODECS is set; a build that must ship this codec \
             needs LIGHTAIR_SVTAV1_LIB_DIR, LIGHTAIR_SVTAV1_SOURCE=build or a package on pkg-config's path"
        );
    } else {
        println!(
            "cargo:warning=lightair-svtav1: SVT-AV1 not found; AV1 software encoding will be unavailable (set LIGHTAIR_SVTAV1_LIB_DIR or LIGHTAIR_SVTAV1_SOURCE=build)"
        );
    }
}

fn from_lib_dir() -> bool {
    let Ok(dir) = env::var("LIGHTAIR_SVTAV1_LIB_DIR") else { return false };
    let name = env::var("LIGHTAIR_SVTAV1_LIB_NAME").unwrap_or_else(|_| "SvtAv1Enc".into());
    println!("cargo:rustc-link-search=native={dir}");
    println!("cargo:rustc-link-lib=static={name}");
    // the library is bundled into this crate when it's built: built again when the file changes
    for file in [format!("{name}.lib"), format!("lib{name}.a")] {
        let path = Path::new(&dir).join(file);
        if path.is_file() {
            println!("cargo:rerun-if-changed={}", path.display());
        }
    }
    // vcpkg builds the encoder's corner detector as a library of its own (`fastfeat`), which
    // the encoder's static library then needs beside it
    let dir = Path::new(&dir);
    if ["fastfeat.lib", "libfastfeat.a"].iter().any(|f| dir.join(f).is_file()) {
        println!("cargo:rustc-link-lib=static=fastfeat");
    }
    link_system_libs();
    true
}

fn link_system_libs() {
    // the encoder's own needs beyond libc
    match env::var("CARGO_CFG_TARGET_OS").as_deref() {
        Ok("linux") | Ok("android") => {
            println!("cargo:rustc-link-lib=m");
            println!("cargo:rustc-link-lib=pthread");
        }
        _ => {}
    }
}

fn cross_compiling() -> bool {
    env::var("TARGET") != env::var("HOST")
}

fn from_pkg_config() -> bool {
    if cross_compiling() {
        return false;
    }
    if env::var_os("PKG_CONFIG_PATH").is_none() {
        // Homebrew's prefixes aren't on pkg-config's default path
        let found: Vec<String> = ["/opt/homebrew/opt/svt-av1/lib/pkgconfig", "/usr/local/opt/svt-av1/lib/pkgconfig"]
            .into_iter()
            .filter(|p| Path::new(p).exists())
            .map(String::from)
            .collect();
        if !found.is_empty() {
            // SAFETY: a build script is single-threaded here
            unsafe { env::set_var("PKG_CONFIG_PATH", found.join(":")) };
        }
    }
    let mut config = pkg_config::Config::new();
    config.atleast_version("3.0.0");
    // a static library when the package has one (a shipped build must not need a dylib)
    config.statik(true);
    match config.probe("SvtAv1Enc") {
        Ok(_) => true,
        Err(_) => pkg_config::Config::new().atleast_version("3.0.0").probe("SvtAv1Enc").is_ok(),
    }
}

fn from_source() -> bool {
    if env::var("LIGHTAIR_SVTAV1_SOURCE").as_deref() != Ok("build") {
        return false;
    }
    let os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let arch = env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
    if !matches!(os.as_str(), "macos" | "linux") {
        panic!(
            "LIGHTAIR_SVTAV1_SOURCE=build supports macOS and Linux; on {os}/{arch} set LIGHTAIR_SVTAV1_LIB_DIR to a \
             prebuilt static library (Windows: vcpkg install svt-av1:x64-windows-static-md)"
        );
    }
    if cross_compiling() {
        panic!("LIGHTAIR_SVTAV1_SOURCE=build builds for the host only; cross-compiling needs LIGHTAIR_SVTAV1_LIB_DIR");
    }
    let out = PathBuf::from(env::var("OUT_DIR").unwrap());
    let prefix = out.join("install");
    let lib = prefix.join("lib").join("libSvtAv1Enc.a");
    if !lib.exists() {
        let tarball = out.join(format!("SVT-AV1-{VERSION}.tar.bz2"));
        if !tarball.exists() || sha256(&tarball) != SHA256 {
            run(Command::new("curl")
                .args(["--fail", "--silent", "--show-error", "--location", "--output"])
                .arg(&tarball)
                .arg(URL));
        }
        let got = sha256(&tarball);
        if got != SHA256 {
            let _ = std::fs::remove_file(&tarball);
            panic!("SVT-AV1 {VERSION} tarball has SHA-256 {got}, expected {SHA256}");
        }
        let src = out.join("src");
        let _ = std::fs::remove_dir_all(&src);
        std::fs::create_dir_all(&src).unwrap();
        run(Command::new("tar").arg("-xjf").arg(&tarball).arg("-C").arg(&src).arg("--strip-components=1"));
        let build = out.join("build");
        let _ = std::fs::remove_dir_all(&build);
        run(Command::new("cmake")
            .arg("-S")
            .arg(&src)
            .arg("-B")
            .arg(&build)
            .args([
                "-DCMAKE_BUILD_TYPE=Release",
                "-DBUILD_SHARED_LIBS=OFF",
                "-DBUILD_APPS=OFF",
                "-DBUILD_DEC=OFF",
                "-DBUILD_TESTING=OFF",
                "-DCMAKE_POSITION_INDEPENDENT_CODE=ON",
                "-DCMAKE_INSTALL_LIBDIR=lib",
            ])
            .arg(format!("-DCMAKE_INSTALL_PREFIX={}", prefix.display())));
        let jobs = env::var("NUM_JOBS").unwrap_or_else(|_| "4".into());
        run(Command::new("cmake").arg("--build").arg(&build).args(["--parallel", &jobs]));
        run(Command::new("cmake").arg("--install").arg(&build));
    }
    println!("cargo:rustc-link-search=native={}", prefix.join("lib").display());
    println!("cargo:rustc-link-lib=static=SvtAv1Enc");
    link_system_libs();
    true
}

fn run(cmd: &mut Command) {
    let status = cmd.status().unwrap_or_else(|e| panic!("can't run {cmd:?}: {e}"));
    assert!(status.success(), "{cmd:?} failed with {status}");
}

fn sha256(path: &Path) -> String {
    use sha2::{Digest, Sha256};
    let bytes = std::fs::read(path).unwrap_or_default();
    Sha256::digest(&bytes).iter().map(|b| format!("{b:02x}")).collect()
}
