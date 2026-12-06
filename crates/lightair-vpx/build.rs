//! Finds or builds libvpx and tells the crate whether it is linked.
//!
//! In order:
//!
//! 1. `LIGHTAIR_VPX_LIB_DIR` (and optionally `LIGHTAIR_VPX_LIB_NAME`, default `vpx`): a directory
//!    holding a prebuilt static library. This is how Windows CI provides it (vcpkg's
//!    `libvpx:x64-windows-static-md`), and any shipped build that brings its own.
//! 2. `LIGHTAIR_VPX_SOURCE=build`: downloads the official release tarball (pinned by SHA-256
//!    below), builds a static `libvpx.a` into `OUT_DIR` with the platform's C compiler and
//!    `make`. macOS, iOS (device and Apple-silicon simulator) and Linux only. Nothing is
//!    downloaded unless this variable is set.
//! 3. `pkg-config` (a developer's Homebrew or distribution package), statically when a static
//!    library exists.
//!
//! `LIGHTAIR_REQUIRE_CODECS=1` makes a missing library a build error instead (for release and
//! CI builds, so a build can't ship without the codec).
//!
//! When none of them finds a library (or the target is not the host and nothing was given), the
//! crate still compiles: `lightair_vpx::AVAILABLE` is `false` and every constructor returns
//! `Error::Unavailable`.

use std::env;
use std::path::{Path, PathBuf};
use std::process::Command;

const VERSION: &str = "1.15.2";
const URL: &str = "https://storage.googleapis.com/downloads.webmproject.org/releases/webm/libvpx-1.15.2.tar.gz";
const SHA256: &str = "79c99e7038c281e63f4540c51c264efd6ab1a8a005a9221d6e1f77109e6f57b5";

fn main() {
    println!("cargo::rustc-check-cfg=cfg(vpx_linked)");
    println!("cargo:rerun-if-changed=build.rs");
    for var in [
        "LIGHTAIR_VPX_LIB_DIR",
        "LIGHTAIR_VPX_LIB_NAME",
        "LIGHTAIR_VPX_SOURCE",
        "PKG_CONFIG_PATH",
        "LIGHTAIR_REQUIRE_CODECS",
    ] {
        println!("cargo:rerun-if-env-changed={var}");
    }
    let linked = from_lib_dir() || from_source() || from_pkg_config();
    if linked {
        println!("cargo:rustc-cfg=vpx_linked");
    } else if env::var("LIGHTAIR_REQUIRE_CODECS").is_ok_and(|v| !v.is_empty() && v != "0") {
        panic!(
            "lightair-vpx: the library was not found and LIGHTAIR_REQUIRE_CODECS is set; a build that must ship this codec \
             needs LIGHTAIR_VPX_LIB_DIR, LIGHTAIR_VPX_SOURCE=build or a package on pkg-config's path"
        );
    } else {
        println!(
            "cargo:warning=lightair-vpx: libvpx not found; VP8/VP9 will be unavailable (set LIGHTAIR_VPX_LIB_DIR or LIGHTAIR_VPX_SOURCE=build)"
        );
    }
}

fn from_lib_dir() -> bool {
    let Ok(dir) = env::var("LIGHTAIR_VPX_LIB_DIR") else { return false };
    let name = env::var("LIGHTAIR_VPX_LIB_NAME").unwrap_or_else(|_| "vpx".into());
    println!("cargo:rustc-link-search=native={dir}");
    println!("cargo:rustc-link-lib=static={name}");
    // the library is bundled into this crate when it's built: built again when the file changes
    for file in [format!("{name}.lib"), format!("lib{name}.a")] {
        let path = Path::new(&dir).join(file);
        if path.is_file() {
            println!("cargo:rerun-if-changed={}", path.display());
        }
    }
    link_system_libs();
    true
}

fn link_system_libs() {
    // libvpx's own needs beyond libc
    match env::var("CARGO_CFG_TARGET_OS").as_deref() {
        Ok("linux") | Ok("android") => println!("cargo:rustc-link-lib=m"),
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
        let found: Vec<String> = ["/opt/homebrew/opt/libvpx/lib/pkgconfig", "/usr/local/opt/libvpx/lib/pkgconfig"]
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
    config.atleast_version("1.8.0");
    // a static library when the package has one (a shipped build must not need a dylib)
    config.statik(true);
    match config.probe("vpx") {
        Ok(_) => true,
        Err(_) => pkg_config::Config::new().probe("vpx").is_ok(),
    }
}

fn from_source() -> bool {
    if env::var("LIGHTAIR_VPX_SOURCE").as_deref() != Ok("build") {
        return false;
    }
    let os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let arch = env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
    let abi = env::var("CARGO_CFG_TARGET_ABI").unwrap_or_default();
    let ios = os == "ios";
    let target = match (os.as_str(), arch.as_str()) {
        // libvpx's `arm64-darwin-gcc` is its iPhone arm64 target (NEON assembly, iPhoneOS SDK);
        // the simulator build retargets the same code through the compiler's `-target`
        ("ios", "aarch64") => "arm64-darwin-gcc",
        ("macos", "aarch64") => "arm64-darwin20-gcc",
        ("macos", "x86_64") => "x86_64-darwin20-gcc",
        ("linux", "aarch64") => "arm64-linux-gcc",
        ("linux", "x86_64") => "x86_64-linux-gcc",
        _ => panic!(
            "LIGHTAIR_VPX_SOURCE=build supports macOS, iOS and Linux; on {os}/{arch} set LIGHTAIR_VPX_LIB_DIR to a \
             prebuilt static libvpx (Windows: vcpkg install libvpx:x64-windows-static-md)"
        ),
    };
    let out = PathBuf::from(env::var("OUT_DIR").unwrap());
    let lib = out.join("build").join("libvpx.a");
    if !lib.exists() {
        let tarball = out.join(format!("libvpx-{VERSION}.tar.gz"));
        if !tarball.exists() || sha256(&tarball) != SHA256 {
            run(Command::new("curl")
                .args(["--fail", "--silent", "--show-error", "--location", "--output"])
                .arg(&tarball)
                .arg(URL));
        }
        let got = sha256(&tarball);
        if got != SHA256 {
            let _ = std::fs::remove_file(&tarball);
            panic!("libvpx {VERSION} tarball has SHA-256 {got}, expected {SHA256}");
        }
        let src = out.join("src");
        let _ = std::fs::remove_dir_all(&src);
        std::fs::create_dir_all(&src).unwrap();
        run(Command::new("tar").arg("-xzf").arg(&tarball).arg("-C").arg(&src).arg("--strip-components=1"));
        let build = out.join("build");
        let _ = std::fs::remove_dir_all(&build);
        std::fs::create_dir_all(&build).unwrap();
        let mut configure = Command::new(src.join("configure"));
        let mut ios_cc = None;
        if ios {
            let simulator = abi == "sim";
            let sdk = if simulator { "iphonesimulator" } else { "iphoneos" };
            let triple = if simulator { "arm64-apple-ios17.0-simulator" } else { "arm64-apple-ios17.0" };
            let root = capture(Command::new("xcrun").args(["--sdk", sdk, "--show-sdk-path"]));
            let clang = capture(Command::new("xcrun").args(["--sdk", sdk, "--find", "clang"]));
            // libvpx's iPhone target adds its own `-miphoneos-version-min` and `-isysroot`, which
            // would turn simulator objects into device ones: a compiler wrapper drops them and
            // puts this build's own target and SDK first
            let wrapper = out.join("ios-clang.sh");
            let script = format!(
                "#!/bin/sh\nfor a; do\n  if [ \"$skip\" = 1 ]; then skip=0; shift; continue; fi\n  case \"$a\" in\n    \
                 -miphoneos-version-min=*) ;;\n    -isysroot) skip=1 ;;\n    *) set -- \"$@\" \"$a\" ;;\n  esac\n  shift\ndone\n\
                 exec \"{clang}\" -target {triple} -isysroot \"{root}\" \"$@\"\n"
            );
            std::fs::write(&wrapper, script).unwrap();
            run(Command::new("chmod").arg("+x").arg(&wrapper));
            ios_cc = Some(wrapper);
        }
        configure.current_dir(&build).args([
            &format!("--target={target}"),
            "--disable-examples",
            "--disable-tools",
            "--disable-docs",
            "--disable-unit-tests",
            "--disable-shared",
            "--enable-static",
            "--enable-pic",
            "--enable-vp8",
            "--enable-vp9",
            "--enable-vp9-highbitdepth",
            "--enable-multithread",
            "--enable-runtime-cpu-detect",
            "--enable-optimizations",
        ]);
        run(&mut configure);
        let jobs = env::var("NUM_JOBS").unwrap_or_else(|_| "4".into());
        let mut make = Command::new("make");
        make.current_dir(&build).arg(format!("-j{jobs}")).arg("libvpx.a");
        if let Some(cc) = &ios_cc {
            // the target's own makefile names the compiler itself; the command line wins over it
            make.arg(format!("CC={}", cc.display())).arg(format!("LD={}", cc.display()));
        }
        run(&mut make);
    }
    println!("cargo:rustc-link-search=native={}", out.join("build").display());
    println!("cargo:rustc-link-lib=static=vpx");
    link_system_libs();
    true
}

fn capture(cmd: &mut Command) -> String {
    let out = cmd.output().unwrap_or_else(|e| panic!("can't run {cmd:?}: {e}"));
    assert!(out.status.success(), "{cmd:?} failed with {}", out.status);
    String::from_utf8_lossy(&out.stdout).trim().to_string()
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
