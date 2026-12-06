//! Running a program and measuring it: wall time, CPU time (user + system) and its peak resident
//! memory. On Unix both come from the kernel's `wait4` accounting of that one child; on Windows
//! from the child's process handle once it has exited (`GetProcessTimes`, and
//! `GetProcessMemoryInfo`'s peak working set).

use std::io::{Read, Write};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

#[cfg(not(windows))]
const FFMPEG: &str = "/opt/homebrew/bin/ffmpeg";
#[cfg(not(windows))]
const FFPROBE: &str = "/opt/homebrew/bin/ffprobe";

/// The ffmpeg program the bench runs.
#[cfg(not(windows))]
pub fn ffmpeg_bin() -> &'static str {
    FFMPEG
}

/// The ffprobe program the bench runs.
#[cfg(not(windows))]
pub fn ffprobe_bin() -> &'static str {
    FFPROBE
}

/// The ffmpeg program the bench runs: `LIGHTAIR_BENCH_FFMPEG`, else `ffmpeg.exe` on the `PATH`.
#[cfg(windows)]
pub fn ffmpeg_bin() -> &'static str {
    static BIN: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    BIN.get_or_init(|| find_on_path("LIGHTAIR_BENCH_FFMPEG", "ffmpeg"))
}

/// The ffprobe program the bench runs: `LIGHTAIR_BENCH_FFPROBE`, else `ffprobe.exe` on the `PATH`.
#[cfg(windows)]
pub fn ffprobe_bin() -> &'static str {
    static BIN: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    BIN.get_or_init(|| find_on_path("LIGHTAIR_BENCH_FFPROBE", "ffprobe"))
}

/// The program `name` from the environment variable `env`, else the first `<name>.exe` on the
/// `PATH`. When that is a launcher with a `<name>.shim` beside it naming the real program, the
/// real program: the launcher would run it as a child of its own, outside the measured process.
#[cfg(windows)]
fn find_on_path(env: &str, name: &str) -> String {
    if let Some(p) = std::env::var_os(env).filter(|p| !p.is_empty()) {
        return p.to_string_lossy().into_owned();
    }
    let exe = format!("{name}.exe");
    for dir in std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()) {
        let found = dir.join(&exe);
        if !found.is_file() {
            continue;
        }
        let real = std::fs::read_to_string(dir.join(format!("{name}.shim"))).ok().and_then(|text| {
            text.lines().find_map(|l| {
                let v = l.trim().strip_prefix("path")?.trim_start().strip_prefix('=')?;
                Some(v.trim().trim_matches('"').to_string())
            })
        });
        return match real {
            Some(r) if std::path::Path::new(&r).is_file() => r,
            _ => found.to_string_lossy().into_owned(),
        };
    }
    name.to_string()
}

/// One measurement of one run (or the per-operation mean of many).
#[derive(Debug, Clone, Default)]
pub struct Meas {
    pub wall_ms: f64,
    pub cpu_ms: f64,
    pub rss_mb: f64,
    /// Units of work done (frames, samples/1000, files...), when the path counts them.
    pub work: Option<f64>,
    /// What the numbers mean or anything else worth reading.
    pub note: String,
}

impl Meas {
    pub fn cpu_pct(&self) -> f64 {
        if self.wall_ms > 0.0 { 100.0 * self.cpu_ms / self.wall_ms } else { 0.0 }
    }

    pub fn rate(&self) -> Option<f64> {
        self.work.map(|w| w / (self.wall_ms / 1000.0).max(1e-9))
    }

    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "wall_ms": round(self.wall_ms, 3), "cpu_ms": round(self.cpu_ms, 3), "rss_mb": round(self.rss_mb, 1),
            "work": self.work, "note": self.note,
        })
    }
}

pub fn round(v: f64, places: i32) -> f64 {
    let k = 10f64.powi(places);
    (v * k).round() / k
}

/// What a finished child left behind.
pub struct Done {
    pub meas: Meas,
    pub success: bool,
    pub stdout_bytes: u64,
    pub stdout: Vec<u8>,
}

type Feed = Box<dyn FnOnce(&mut dyn Write) + Send>;

#[derive(Default)]
pub struct Options {
    /// Keep stdout (else it's counted and dropped).
    pub keep_stdout: bool,
    /// Written to the child's stdin by a thread, then closed.
    pub feed: Option<Feed>,
}

#[cfg(unix)]
fn tv_ms(t: libc::timeval) -> f64 {
    t.tv_sec as f64 * 1000.0 + t.tv_usec as f64 / 1000.0
}

/// How a finished child went: whether it succeeded, its CPU time (ms), its peak resident memory
/// (MB) and the wall time from the start to its exit.
struct Exit {
    success: bool,
    cpu_ms: f64,
    rss_mb: f64,
    wall: Duration,
}

/// Waits for `child` and takes the kernel's accounting of it.
#[cfg(unix)]
fn wait_measured(child: Child, start: Instant) -> anyhow::Result<Exit> {
    let pid = child.id() as libc::pid_t;
    let mut status = 0i32;
    let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
    let r = unsafe { libc::wait4(pid, &mut status, 0, &mut ru) };
    let wall = start.elapsed();
    anyhow::ensure!(r == pid, "wait4 failed");
    // the std handle must not wait again
    std::mem::forget(child);
    Ok(Exit {
        success: libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0,
        cpu_ms: tv_ms(ru.ru_utime) + tv_ms(ru.ru_stime),
        // macOS reports bytes
        rss_mb: ru.ru_maxrss as f64 / (1024.0 * 1024.0),
        wall,
    })
}

/// Waits for `child` and reads its times and peak memory from its handle, which stays open
/// until `child` is dropped at the end.
#[cfg(windows)]
fn wait_measured(mut child: Child, start: Instant) -> anyhow::Result<Exit> {
    use std::os::windows::io::AsRawHandle;
    let status = child.wait()?;
    let wall = start.elapsed();
    let (cpu_ms, rss_mb) = win::usage(windows::Win32::Foundation::HANDLE(child.as_raw_handle()));
    Ok(Exit { success: status.success(), cpu_ms, rss_mb, wall })
}

#[cfg(windows)]
mod win {
    use windows::Win32::Foundation::{FILETIME, HANDLE};
    use windows::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
    use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};

    /// A FILETIME duration (100 ns units) in ms.
    fn ft_ms(t: FILETIME) -> f64 {
        (((t.dwHighDateTime as u64) << 32) | t.dwLowDateTime as u64) as f64 / 10_000.0
    }

    /// A process's CPU time (user + kernel, ms) and its peak working set (MB); 0 for what
    /// Windows doesn't say.
    pub fn usage(process: HANDLE) -> (f64, f64) {
        let (mut created, mut exited, mut kernel, mut user) =
            (FILETIME::default(), FILETIME::default(), FILETIME::default(), FILETIME::default());
        // SAFETY: an open process handle and four FILETIMEs to fill
        let cpu = unsafe { GetProcessTimes(process, &mut created, &mut exited, &mut kernel, &mut user) }
            .map_or(0.0, |_| ft_ms(kernel) + ft_ms(user));
        let mut mem = PROCESS_MEMORY_COUNTERS { cb: size_of::<PROCESS_MEMORY_COUNTERS>() as u32, ..Default::default() };
        // SAFETY: an open process handle and a counters struct of the size given
        let peak = unsafe { GetProcessMemoryInfo(process, &mut mem, mem.cb) }
            .map_or(0.0, |_| mem.PeakWorkingSetSize as f64 / (1024.0 * 1024.0));
        (cpu, peak)
    }

    /// This process's usage.
    #[cfg_attr(not(feature = "lightair"), allow(dead_code))]
    pub fn own() -> (f64, f64) {
        // SAFETY: the current process's pseudo handle, which needs no closing
        usage(unsafe { GetCurrentProcess() })
    }
}

/// Runs `cmd`, draining its stdout, and measures it.
pub fn measure(mut cmd: Command, opts: Options) -> anyhow::Result<Done> {
    cmd.stdin(if opts.feed.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let start = Instant::now();
    let mut child = cmd.spawn()?;
    let mut stdout = child.stdout.take().unwrap();
    let keep = opts.keep_stdout;
    let reader = std::thread::spawn(move || {
        let mut kept = Vec::new();
        let mut buf = vec![0u8; 1 << 20];
        let mut total = 0u64;
        loop {
            match stdout.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    total += n as u64;
                    if keep {
                        kept.extend_from_slice(&buf[..n]);
                    }
                }
            }
        }
        (total, kept)
    });
    let feeder = opts.feed.map(|f| {
        let mut stdin = child.stdin.take().unwrap();
        std::thread::spawn(move || {
            f(&mut stdin);
        })
    });
    let exit = wait_measured(child, start)?;
    if let Some(f) = feeder {
        let _ = f.join();
    }
    let (total, kept) = reader.join().unwrap_or((0, Vec::new()));
    Ok(Done {
        meas: Meas {
            wall_ms: exit.wall.as_secs_f64() * 1000.0,
            cpu_ms: exit.cpu_ms,
            rss_mb: exit.rss_mb,
            work: None,
            note: String::new(),
        },
        success: exit.success,
        stdout_bytes: total,
        stdout: kept,
    })
}

#[cfg_attr(not(feature = "lightair"), allow(dead_code))]
/// This process's CPU time so far (user + system), in ms.
#[cfg(unix)]
pub fn self_cpu_ms() -> f64 {
    let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
    unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut ru) };
    tv_ms(ru.ru_utime) + tv_ms(ru.ru_stime)
}

#[cfg_attr(not(feature = "lightair"), allow(dead_code))]
/// This process's CPU time so far (user + kernel), in ms.
#[cfg(windows)]
pub fn self_cpu_ms() -> f64 {
    win::own().0
}

pub fn ffmpeg(args: &[&str]) -> Command {
    let mut c = Command::new(ffmpeg_bin());
    c.args(["-hide_banner", "-nostdin", "-v", "error"]).args(args);
    c
}

pub fn ffmpeg_owned(args: &[String]) -> Command {
    let mut c = Command::new(ffmpeg_bin());
    c.args(["-hide_banner", "-nostdin", "-v", "error"]).args(args);
    c
}

/// VMAF (model 0.6.1, plus `features` such as `psnr` or `float_ssim`) of two raw 8-bit yuv420p
/// files of `w`×`h`, as libvmaf's JSON log in `out`: by the `vmaf` tool, or where it isn't
/// installed by FFmpeg's libvmaf filter (the same library, model and log). False when neither
/// ran.
pub fn vmaf_json(reference: &Path, distorted: &Path, (w, h): (u32, u32), features: &[&str], out: &Path) -> bool {
    let (r, d, o) = (reference.display().to_string(), distorted.display().to_string(), out.display().to_string());
    let mut tool = Command::new("vmaf");
    tool.args(["--reference", &r, "--distorted", &d, "--width", &w.to_string(), "--height", &h.to_string()]).args([
        "--pixel_format",
        "420",
        "--bitdepth",
        "8",
        "--model",
        "version=vmaf_v0.6.1",
    ]);
    for f in features {
        tool.args(["--feature", f]);
    }
    tool.args(["--threads", "4", "--json", "--output", &o]);
    match tool.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status() {
        Ok(s) => return s.success(),
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return false,
        Err(_) => {}
    }
    // the log's path relative to its folder (FFmpeg's filter options take no drive colons)
    let (Some(dir), Some(name)) = (out.parent(), out.file_name()) else { return false };
    let size = format!("{w}x{h}");
    let feature = features.iter().map(|f| format!("name={f}")).collect::<Vec<_>>().join("\\|");
    let mut filter = format!(
        "[0:v][1:v]libvmaf=model=version=vmaf_v0.6.1:n_threads=4:log_fmt=json:log_path={}",
        name.to_string_lossy()
    );
    if !feature.is_empty() {
        filter.push_str(&format!(":feature={feature}"));
    }
    let raw = |p: &str| ["-f", "rawvideo", "-pix_fmt", "yuv420p", "-s", &size, "-i", p].map(String::from);
    let mut args: Vec<String> = Vec::new();
    args.extend(raw(&d));
    args.extend(raw(&r));
    args.extend(["-lavfi", &filter, "-f", "null", "-"].map(String::from));
    let mut c = ffmpeg_owned(&args);
    c.current_dir(dir);
    c.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success())
}

/// Runs a command to completion and returns its stdout (not measured).
pub fn capture(mut cmd: Command) -> anyhow::Result<Vec<u8>> {
    let out = cmd.stdin(Stdio::null()).stderr(Stdio::null()).output()?;
    anyhow::ensure!(out.status.success(), "{cmd:?} failed");
    Ok(out.stdout)
}

pub fn run_ok(mut cmd: Command) -> anyhow::Result<()> {
    let out = cmd.stdin(Stdio::null()).output()?;
    anyhow::ensure!(out.status.success(), "{cmd:?} failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    Ok(())
}

/// The median of runs by wall time (CPU and memory from that same run).
pub fn median(mut runs: Vec<Meas>) -> Meas {
    runs.sort_by(|a, b| a.wall_ms.total_cmp(&b.wall_ms));
    let mid = runs.len() / 2;
    runs.swap_remove(mid)
}

/// `p`-th percentile (0..1) of a list.
pub fn percentile(v: &mut [f64], p: f64) -> f64 {
    if v.is_empty() {
        return 0.0;
    }
    v.sort_by(|a, b| a.total_cmp(b));
    v[((v.len() - 1) as f64 * p).round() as usize]
}

#[cfg_attr(not(feature = "lightair"), allow(dead_code))]
/// This process's peak resident memory in MB.
#[cfg(unix)]
pub fn self_rss_mb() -> f64 {
    let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
    unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut ru) };
    ru.ru_maxrss as f64 / (1024.0 * 1024.0)
}

#[cfg_attr(not(feature = "lightair"), allow(dead_code))]
/// This process's peak working set in MB.
#[cfg(windows)]
pub fn self_rss_mb() -> f64 {
    win::own().1
}
